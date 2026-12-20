use super::*;

#[derive(Clone)]
pub(crate) struct Form {
    pub grid: gtk::Grid,
    id: String,
    name: gtk::Entry,
    region: gtk::Entry,
    endpoint: gtk::Entry,
    bucket: gtk::Entry,
    prefix: gtk::Entry,
    access: gtk::Entry,
    secret: gtk::PasswordEntry,
    read_only: gtk::CheckButton,
}
impl Form {
    pub fn new(initial: &Settings) -> Self {
        let grid = gtk::Grid::builder()
            .row_spacing(10)
            .column_spacing(12)
            .margin_start(18)
            .margin_end(18)
            .margin_top(18)
            .margin_bottom(18)
            .build();
        let add = |row, title: &str, w: &gtk::Widget| {
            let label = gtk::Label::builder().label(title).xalign(1.0).build();
            grid.attach(&label, 0, row, 1, 1);
            grid.attach(w, 1, row, 1, 1);
        };
        let entry = |row, title: &str, value: &str| {
            let e = gtk::Entry::builder().text(value).hexpand(true).build();
            add(row, title, e.upcast_ref());
            e
        };
        let name = entry(0, "Display name", &initial.name);
        let provider = gtk::DropDown::from_strings(&[
            "Amazon S3",
            "Backblaze B2",
            "Google Cloud Storage",
            "Other S3-compatible",
        ]);
        add(1, "Storage", provider.upcast_ref());
        let region = entry(2, "Region", &initial.region);
        let endpoint = entry(3, "HTTPS endpoint", &initial.endpoint);
        let preset = |index, region: &str| match index {
            0 => format!("https://s3.{region}.amazonaws.com"),
            1 => format!("https://s3.{region}.backblazeb2.com"),
            2 => "https://storage.googleapis.com".to_owned(),
            _ => String::new(),
        };
        provider.set_selected(
            (0..3)
                .find(|&i| preset(i, &initial.region) == initial.endpoint.trim_end_matches('/'))
                .unwrap_or(3),
        );
        endpoint.set_editable(provider.selected() == 3);
        let ep = endpoint.clone();
        let preset_provider = provider.downgrade();
        region.connect_changed(move |e| {
            let Some(p) = preset_provider.upgrade() else {
                return;
            };
            if p.selected() != 3 {
                ep.set_text(&preset(p.selected(), e.text().trim()));
            }
        });
        let ep = endpoint.clone();
        let reg = region.clone();
        provider.connect_selected_notify(move |p| {
            let i = p.selected();
            ep.set_editable(i == 3);
            reg.set_text(match i {
                0 => "us-east-1",
                1 => "us-west-004",
                2 => "auto",
                _ => "us-east-1",
            });
            ep.set_text(&preset(i, &reg.text()));
        });
        let bucket = entry(4, "Bucket name", &initial.bucket);
        bucket.set_placeholder_text(Some("e.g. my-attachments"));
        bucket.set_tooltip_text(Some(
            "Enter the bucket name exactly as shown by your provider. Leave out the bucket ID, URL and folder prefix.",
        ));
        let access = entry(5, "Access key ID", &initial.access_key);
        let secret = gtk::PasswordEntry::builder()
            .placeholder_text("Secret access key")
            .build();
        if !initial.access_key.is_empty() {
            let saved = initial.clone();
            let fields = [&endpoint, &region, &access];
            let entries = fields.map(|e| e.downgrade());
            let key = secret.clone();
            let update = move |_: &gtk::Entry| {
                let [Some(ep), Some(reg), Some(id)] = entries.each_ref().map(|e| e.upgrade())
                else {
                    return;
                };
                key.set_placeholder_text(Some(
                    if saved.can_keep_secret(&ep.text(), &reg.text(), &id.text()) {
                        "Leave blank to keep the saved key"
                    } else {
                        "Re-enter the secret key"
                    },
                ));
            };
            update(&endpoint);
            for entry in fields {
                entry.connect_changed(update.clone());
            }
        }
        add(6, "Secret key", secret.upcast_ref());

        let prefix = entry(7, "Folder prefix", &initial.prefix);
        prefix.set_placeholder_text(Some("Optional, e.g. work/attachments"));
        let read_only = gtk::CheckButton::builder()
            .label("Read only · for retrieving older files")
            .active(initial.read_only)
            .build();
        grid.attach(&read_only, 1, 8, 1, 1);
        let note=gtk::Label::builder().wrap(true).xalign(0.).max_width_chars(56).css_classes(["dim-label"])
        .label("Use a private bucket. Allow listing and reading thurn/files/ under the prefix. Sharing also needs write and delete access. Google requires an HMAC key.\n\nAnyone with a link can download until it expires. Links include the access key ID. Expiration leaves files in storage.").build();
        grid.attach(&note, 0, 9, 2, 1);
        Self {
            grid,
            id: initial.id.clone(),
            name,
            region,
            endpoint,
            bucket,
            prefix,
            access,
            secret,
            read_only,
        }
    }
    pub(crate) fn values(&self) -> Settings {
        Settings {
            id: self.id.clone(),
            name: self.name.text().trim().into(),
            enabled: true,
            region: self.region.text().trim().into(),
            endpoint: self.endpoint.text().trim().trim_end_matches('/').into(),
            bucket: self.bucket.text().trim().into(),
            access_key: self.access.text().trim().into(),
            prefix: self.prefix.text().trim().trim_matches('/').into(),
            read_only: self.read_only.is_active(),
            ..Default::default()
        }
    }
    pub fn run(
        &self,
        paths: Paths,
        test: bool,
        window: &gtk::Window,
        done: impl FnOnce(anyhow::Result<String>) + 'static,
    ) {
        let storage = self.values();
        let key = self.secret.text();
        let window = window.clone();
        window.set_sensitive(false);
        window.set_deletable(false);
        glib::spawn_future_local(async move {
            let result = work(move || {
                if test {
                    thurn_core::send::block_on(async {
                        storage.check(&paths, key.trim())?.test().await
                    })?;
                } else {
                    Accounts::save(&paths, storage.clone(), key.trim())?;
                }
                Ok(storage.id)
            })
            .await;
            window.set_sensitive(true);
            window.set_deletable(true);
            done(result);
        });
    }
}

pub(crate) struct RuleForm {
    original: Rule,
    targets: Vec<String>,
    ids: Vec<String>,
    account: gtk::DropDown,
    mode: gtk::DropDown,
    threshold: gtk::SpinButton,
    days: gtk::SpinButton,
    switch: gtk::CheckButton,
}
impl RuleForm {
    pub(crate) fn focus_storage(&self) {
        self.account.grab_focus();
    }

    pub(crate) fn selected(&self) -> &str {
        &self.ids[self.account.selected() as usize]
    }

    pub(crate) fn select(&self, id: &str) {
        if let Some(i) = self.ids.iter().position(|v| v == id) {
            self.account.set_selected(i as u32);
        }
    }

    pub fn new(
        a: &Accounts,
        mail: &str,
        grid: &gtk::Grid,
        edit: &gtk::Button,
        add: &gtk::Button,
    ) -> Self {
        let original = a.rule(mail);
        let storage: Vec<_> = a.storage.iter().filter(|s| !s.read_only).collect();
        let mut names = vec!["None"];
        names.extend(storage.iter().map(|s| s.name.as_str()));
        let mut ids = vec![String::new()];
        ids.extend(storage.iter().map(|s| s.id.clone()));
        let account = gtk::DropDown::from_strings(&names);
        account.set_hexpand(true);
        account.set_selected(
            ids.iter()
                .position(|s| s == &original.storage)
                .unwrap_or_default() as u32,
        );
        let mode = gtk::DropDown::from_strings(&[
            "Disabled",
            "Ask before sharing",
            "Automatic",
            "Manual only",
        ]);
        mode.set_selected(original.mode as u32);
        let threshold = gtk::SpinButton::with_range(1., 5000., 1.);
        threshold.set_value(original.threshold_mb as f64);
        let days = gtk::SpinButton::with_range(1., 7., 1.);
        days.set_value(original.days as f64);
        let switch = gtk::CheckButton::builder()
            .label("Allow switching storage while composing")
            .active(original.allow_switch)
            .build();
        let choices = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        choices.append(&account);
        choices.append(edit);
        choices.append(add);
        let fields: [(&str, &gtk::Widget); 4] = [
            ("Storage account", choices.upcast_ref()),
            ("Sharing mode", mode.upcast_ref()),
            ("Share from (MB)", threshold.upcast_ref()),
            ("New link lifetime (days)", days.upcast_ref()),
        ];
        for (i, (label, widget)) in fields.into_iter().enumerate() {
            grid.attach(
                &gtk::Label::builder()
                    .label(label)
                    .xalign(1.)
                    .css_classes(["dim"])
                    .build(),
                0,
                i as i32,
                1,
                1,
            );
            grid.attach(widget, 1, i as i32, 1, 1);
        }
        switch.set_tooltip_text(Some(
            "Let this account use another writable storage account for an individual message.",
        ));
        grid.attach(&switch, 1, 4, 1, 1);
        let summary = gtk::Label::builder()
            .wrap(true)
            .xalign(0.)
            .max_width_chars(48)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .css_classes(["dim"])
            .build();
        grid.attach(&summary, 1, 5, 1, 1);
        let controls = (
            account.downgrade(),
            mode.downgrade(),
            threshold.downgrade(),
            days.downgrade(),
        );
        let update_summary = move || {
            let (Some(a), Some(m), Some(t), Some(d)) = (
                controls.0.upgrade(),
                controls.1.upgrade(),
                controls.2.upgrade(),
                controls.3.upgrade(),
            ) else {
                return;
            };
            let name = a
                .selected_item()
                .and_downcast::<gtk::StringObject>()
                .map(|s| s.string())
                .unwrap_or_default();
            let mut text = match m.selected() {
                1 => format!(
                    "Ask before sharing files of {} MB or more via {name}.",
                    t.value_as_int()
                ),
                2 => format!(
                    "Automatically share files of {} MB or more via {name} when sending.",
                    t.value_as_int()
                ),
                3 => format!(
                    "Use Share File in the composer to share via {name}. Attach keeps files in the email."
                ),
                _ => "Files are attached directly. Sharing is off for this account.".to_string(),
            };
            if m.selected() != 0 {
                let n = d.value_as_int();
                text.push_str(&format!(
                    " New links last {n} {}. Reused links keep their original expiry.",
                    if n == 1 { "day" } else { "days" }
                ));
            }
            summary.set_text(&text);
        };
        update_summary();
        for choice in [&account, &mode] {
            let update = update_summary.clone();
            choice.connect_selected_notify(move |_| update());
        }
        for spin in [&threshold, &days] {
            let update = update_summary.clone();
            spin.connect_value_changed(move |_| update());
        }
        edit.set_sensitive(account.selected() != 0);
        let button = edit.clone();
        account.connect_selected_notify(move |a| button.set_sensitive(a.selected() != 0));
        let (t, d, sw) = (threshold.clone(), days.clone(), switch.clone());
        let update = move |m: &gtk::DropDown| {
            t.set_sensitive(matches!(m.selected(), 1 | 2));
            d.set_sensitive(m.selected() != 0);
            sw.set_sensitive(m.selected() != 0);
        };
        update(&mode);
        mode.connect_selected_notify(update);
        let m = mode.clone();
        let activate = move |a: &gtk::DropDown| {
            m.set_sensitive(a.selected() != 0);
            if a.selected() == 0 {
                m.set_selected(0)
            }
        };
        activate(&account);
        let m = mode.clone();
        account.connect_selected_notify(move |a| {
            activate(a);
            if a.selected() != 0 && m.selected() == Mode::Disabled as u32 {
                m.set_selected(Mode::Ask as u32);
            }
        });
        Self {
            original,
            targets: std::iter::once(String::new())
                .chain(storage.iter().map(|s| s.target()))
                .collect(),
            ids,
            account,
            mode,
            threshold,
            days,
            switch,
        }
    }
    pub fn change(&self) -> Option<thurn_core::sharing::RuleChange> {
        let rule = Rule {
            storage: self.ids[self.account.selected() as usize].clone(),
            mode: [Mode::Disabled, Mode::Ask, Mode::Automatic, Mode::Manual]
                [self.mode.selected() as usize],
            threshold_mb: self.threshold.value_as_int() as u32,
            days: self.days.value_as_int() as u32,
            allow_switch: self.switch.is_active(),
        };
        (rule != self.original).then(|| thurn_core::sharing::RuleChange {
            previous: self.original.clone(),
            rule,
            target: self.targets[self.account.selected() as usize].clone(),
        })
    }
}
