use super::*;
use crate::terminal::{print, println};

pub(super) enum AccountAction {
    EditConfig,
    Test(String),
    Add,
    Remove(String),
}

impl App {
    pub(super) fn poll_account(&mut self, term: &mut ratatui::DefaultTerminal) -> Result<()> {
        if let Some(action) = self.account_action.take() {
            let (changed, stopped) = suspended(term, || {
                // Removal needs exclusive use of the profile. Resume sync on
                // cancellation and errors as well as after successful removal.
                let stopped = matches!(action, AccountAction::Remove(_));
                if stopped { self.engine.stop(); }
                let changed = self.run_account_action(action);
                println!();
                print!("Press Enter to return to thurn ");
                let _ = std::io::Write::flush(&mut std::io::stdout());
                let _ = std::io::stdin().read_line(&mut String::new());
                (changed, stopped)
            })?;
            if (changed || stopped)
                && let Err(e) = self.restart() {
                    (self.status, self.error) = (format!("{e:#}"), true);
                }
        }
        Ok(())
    }
}
impl App {
    /// Runs in the plain terminal. Returns true if the config changed.
    pub(super) fn run_account_action(&mut self, action: AccountAction) -> bool {
        use crate::accounts_ui::{self, Args};
        let args = |pos: Vec<String>| Args { flags: Default::default(), switches: vec![], positional: pos };
        let result = match action {
            AccountAction::EditConfig => thurn_app::accounts::edit_config(&self.paths.config_file, crate::compose_ui::run_editor),
            AccountAction::Test(name) => accounts_ui::test(&self.cfg, &self.paths, Some(&name)).map(|_| false),
            AccountAction::Add => accounts_ui::add(&self.paths, &args(vec![])).map(|_| true),
            AccountAction::Remove(name) => accounts_ui::remove(&self.paths, &args(vec![name])).map(|_| true),
        };
        match result {
            Ok(changed) => changed,
            Err(e) => {
                println!();
                println!("{e:#}");
                false
            }
        }
    }

    /// Reload the config and restart syncing with it.
    pub(super) fn restart(&mut self) -> Result<()> {
        let cfg = Config::existing(&self.paths.config_file)?;
        let (tx, rx) = mpsc::channel();
        self.engine = Engine::start(&cfg, &self.paths, tx, false)?;
        self.rx = rx;
        self.cfg = cfg;
        self.contacts.reload(&self.paths);
        self.preview = None;
        self.accounts = self.accounts.map(|s| s.min(self.account_count().saturating_sub(1)));
        self.status = "config reloaded".into();
        self.reload_folders()?;
        self.reload_rows()?;
        self.show_preview(true)
    }
}

impl App {
    pub(super) fn account_count(&self) -> usize {
        self.cfg.accounts.len() + self.cfg.dav.len() + self.cfg.local.len()
    }

    pub(super) fn draw_accounts(&mut self, f: &mut Frame, sel: usize) {
        let area = f.area();
        let w = area.width.saturating_sub(8).min(110);
        let h = (self.account_count() as u16 * 2 + 4).min(area.height.saturating_sub(4));
        let r = Rect { x: area.x + (area.width - w) / 2, y: area.y + 2, width: w, height: h };
        let mut lines = Vec::new();
        for (i, a) in self.cfg.accounts.iter().enumerate() {
            let ids = a.identities.iter().map(|i| i.address.as_str()).collect::<Vec<_>>().join(", ");
            let sending = match &a.smtp {
                _ if !a.enabled => "account disabled".into(),
                _ if !a.mail_enabled => "mail disabled".into(),
                _ if a.sends_through_graph() => "Microsoft Graph".into(),
                Some(s) => format!("SMTP {}:{}", s.host, s.port()),
                None if a.is_jmap() => "JMAP submission".into(),
                None => "receive only".into(),
            };
            let style = if i == sel { Style::new().add_modifier(Modifier::REVERSED) } else { Style::new() };
            lines.push(Line::styled(format!(" {:<14} {}", a.label(), ids), style.add_modifier(Modifier::BOLD)));
            lines.push(Line::styled(format!("   {}   {sending}", a.server()), style));
        }
        for (i, d) in self.cfg.dav.iter().enumerate() {
            let style = if self.cfg.accounts.len() + i == sel { Style::new().add_modifier(Modifier::REVERSED) } else { Style::new() };
            lines.push(Line::styled(format!(" {}   {}", self.cfg.account_label(&d.name), d.kind.label()), style.add_modifier(Modifier::BOLD)));
            lines.push(Line::styled(format!("   {}   {}", d.user, d.url), style));
        }
        for local in &self.cfg.local {
            let style = if lines.len() / 2 == sel { Style::new().add_modifier(Modifier::REVERSED) } else { Style::new() };
            lines.push(Line::styled(format!(" {}   Local Maildir", self.cfg.account_label(&local.name)), style.add_modifier(Modifier::BOLD)));
            lines.push(Line::styled(format!("   {}", local.path.display()), style));
        }
        let visible = usize::from(h.saturating_sub(3)) / 2;
        let first = (sel + 1).saturating_sub(visible.max(1));
        self.hit.popup_top = first;
        let mut lines: Vec<_> = lines.into_iter().skip(first * 2).take(visible * 2).collect();
        lines.push(Line::styled(" t test   a add   e edit config   d remove   Esc close", Style::new().fg(Color::DarkGray)));
        let block = Block::new().borders(Borders::ALL).border_style(Style::new().fg(Color::Cyan)).title(" Accounts ");
        f.render_widget(Clear, r);
        f.render_widget(Paragraph::new(lines).block(block), r);
        self.hit.popup = Some((r, r.y + 1));
    }
}
