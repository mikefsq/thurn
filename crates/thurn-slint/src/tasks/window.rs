//! Window life: open, layout, keys, refresh, saved state.
use super::*;
use slint::platform::Key;

/// Text of a key event.
pub(super) fn is(text: &str, key: Key) -> bool { text == SharedString::from(key).as_str() }

impl TaskWindow {
    pub(super) fn open(gui: &Gui) -> Result<Rc<Self>> {
        let window = TasksWindow::new()?;
        let p = Prefs::load(&gui.store)?;
        let size = |saved: i32, usual: i32| if saved > 0 { saved } else { usual } as f32;
        let (width, left) = (size(p.width, 1130), size(p.left, 214));
        window.window().set_size(LogicalSize::new(width, size(p.height, 730)));
        let shell = window.global::<TaskShell>();
        shell.set_side_width(left);
        // The saved right position is the width of the outline.
        shell.set_details_width((width - if p.hide_nav { 0. } else { left + 5. } - 5. - size(p.right, 555)).max(220.));
        shell.set_nav_on(!p.hide_nav);
        shell.set_details_on(!p.hide_inspector);
        shell.set_compact(p.compact);
        shell.set_month_on(p.mini_calendar);
        shell.set_status("Loading tasks…".into());
        let month = planner::range(&p.view).map_or_else(|| jiff::ZonedDateTime::now().date(), |v| v.0).first_of_month();
        let me = Rc::new(Self {
            gui: gui.weak(),
            window,
            frame: RefCell::default(),
            prefs: RefCell::new(p),
            model: RefCell::default(),
            busy: Cell::default(),
            dirty: Cell::default(),
            narrow: Cell::default(),
            detail_page: Cell::default(),
            inline_edit: Cell::default(),
            picking: Cell::default(),
            refresh_deferred: Cell::default(),
            refresh_generation: Cell::default(),
            saved_view: Cell::default(),
            reviewing: RefCell::default(),
            review_order: RefCell::default(),
            folded: RefCell::default(),
            month: Cell::new(month),
            deadline_drop: Cell::default(),
            acknowledged: RefCell::default(),
            positions: Default::default(),
            visible: RefCell::default(),
            shown: RefCell::default(),
            rows: Rc::default(),
            drag: Default::default(),
            nav: Default::default(),
            menu: RefCell::default(),
            pick: RefCell::default(),
            entry: RefCell::default(),
            editing: RefCell::default(),
            quick: RefCell::default(),
            mail_origin: RefCell::default(),
            agenda: RefCell::default(),
            undo: Default::default(),
            picks: RefCell::default(),
        });
        let frame = gui.adopt(&me.window, None, false);
        frame.workspace();
        let weak = Rc::downgrade(&me);
        frame.may_close.replace(Some(Rc::new(move || weak.upgrade().is_none_or(|w| !w.prevent_quit()))));
        let weak = gui.weak();
        frame.on_closed(move || if let Some(g) = weak.upgrade() { drop(g.tasks.window.take()); });
        me.frame.replace(Some(frame));
        gui.tasks.window.replace(Some(me.clone()));
        me.connect();
        editor::connect(&me);
        me.reload();
        me.layout();
        me.watch();
        gui.check_linked_deadlines();
        gui.calendar_sync.request_view();
        Ok(me)
    }

    /// Callback that runs only while the window lives.
    pub(super) fn on(self: &Rc<Self>, f: impl Fn(&Rc<Self>) + 'static) -> impl Fn() + 'static {
        let weak = Rc::downgrade(self);
        move || if let Some(w) = weak.upgrade() { f(&w) }
    }

    fn connect(self: &Rc<Self>) {
        let shell = self.window.global::<TaskShell>();
        let weak = Rc::downgrade(self);
        shell.on_run(move |action| if let Some(w) = weak.upgrade() { w.act(&action) });
        let weak = Rc::downgrade(self);
        shell.on_narrowed(move |narrow| if let Some(w) = weak.upgrade() { w.set_narrow(narrow) });
        let weak = Rc::downgrade(self);
        shell.on_key(move |text, ctrl, shift, alt| weak.upgrade().is_some_and(|w| w.window_key(&text, ctrl, shift, alt)));
        self.connect_outline();
        self.connect_entry();
        self.connect_navigation();
        self.connect_search();
        self.connect_drag();
        controls::connect(self, self.window.global::<DatePick>());
    }

    /// Toolbar, bottom bar and Actions menu.
    pub(super) fn act(self: &Rc<Self>, action: &str) {
        let shell = self.window.global::<TaskShell>();
        match action {
            "toggle-nav" => {
                shell.set_nav_on(!shell.get_nav_on());
                self.layout();
            }
            "toggle-details" => {
                if shell.get_show_details() && !self.ready() { return; }
                let on = !shell.get_details_on();
                shell.set_details_on(on);
                self.detail_page.set(on);
                self.layout();
            }
            "toggle-compact" => {
                let on = !shell.get_compact();
                shell.set_compact(on);
                self.prefs.borrow_mut().compact = on;
                self.draw();
            }
            "toggle-month" => {
                let on = !shell.get_month_on();
                shell.set_month_on(on);
                self.prefs.borrow_mut().mini_calendar = on;
                if !on { self.deadline_drop.set(false); }
                self.month_grid();
            }
            "back" => self.go_back(),
            "new" => self.capture(false, None, None),
            "organize-inbox" => self.browse_inbox(0),
            "new-project" => self.capture(true, None, None),
            "new-list" => self.new_list(),
            "manage-lists" => self.manage_lists(),
            "undo" => self.undo(),
            "hide-done" => if self.ready() {
                self.acknowledged.borrow_mut().clear();
                self.draw();
                self.focus_selection();
            },
            "title" => self.inline(),
            "tags" | "project" => self.quick_pick(action == "project"),
            "project-view" => self.show_project(),
            "set-plan" | "set-due" => self.pick_dates(action == "set-plan"),
            "below" | "child" => self.add_row(action == "child", None),
            "paste" => self.paste_rows(),
            "toggle-flag" => self.toggle_flags(),
            "move" => self.move_list(),
            "delete" | "remove" => self.delete(action == "remove"),
            "done" | "reopen" | "complete" => self.complete(&self.selected(), action != "reopen", action == "complete"),
            "today" | "review" | "organize" => self.adjust(action),
            "show" => self.reveal_selected(),
            _ => self.arrange(action),
        }
    }

    pub(super) fn reveal_selected(self: &Rc<Self>) {
        if !self.ready() { return; }
        let Some(i) = self.single() else { return };
        let m = self.model();
        let item = &m.items[i];
        {
            let mut p = self.prefs.borrow_mut();
            p.nav_open.insert(navigation::STORAGE.into());
            p.nav_closed.remove(&m.lists[m.index(item.task.calendar)].account);
        }
        self.jump(item.task.binding.list.id.to_string(), &item.id());
        self.show_details();
    }

    pub(super) fn new_list(&self) { if let Some(g) = self.gui.upgrade() { g.new_task_list(); } }

    pub(super) fn manage_lists(&self) { if let Some(g) = self.gui.upgrade() { g.manage_collections(); } }

    /// Keys that no focused control took.
    fn window_key(self: &Rc<Self>, text: &str, ctrl: bool, shift: bool, alt: bool) -> bool {
        if self.picking.get() { return false; }
        if is(text, Key::Escape) && self.window.global::<TaskEditor>().get_form().availability.open {
            self.window.global::<TaskEditor>().invoke_schedule("close".into(), 0);
            return true;
        }
        let editing = self.typing();
        match text {
            "n" if ctrl => self.capture(false, None, None),
            "s" if ctrl => self.save_form(false),
            "o" | "O" if ctrl && shift && !alt && self.can_organize() => self.save_organized(),
            "f" if ctrl => self.window.invoke_focus_search(),
            t if is(t, Key::Escape) => {
                if self.cancel_drag() {}
                else if self.dirty.get() { self.cancel() }
                else { self.go_back() }
            }
            _ if editing => return false,
            t if alt && is(t, Key::LeftArrow) => self.arrange("out"),
            t if alt && is(t, Key::RightArrow) => self.arrange("in"),
            t if alt && is(t, Key::UpArrow) => self.arrange("up"),
            t if alt && is(t, Key::DownArrow) => self.arrange("down"),
            "z" if ctrl => self.undo(),
            t if ctrl && is(t, Key::Return) => self.complete_by_key(),
            t if is(t, Key::F2) => self.inline(),
            t if is(t, Key::Insert) => self.subtask(),
            t if is(t, Key::Delete) => self.delete(false),
            _ => return false,
        }
        true
    }

    fn typing(&self) -> bool {
        self.inline_edit.get() || self.window.get_search_focus() || !self.window.global::<TaskEditor>().get_typing().is_empty()
    }

    pub(super) fn model(&self) -> Rc<Model> { self.model.borrow().clone() }

    pub(super) fn say(&self, msg: &str) {
        self.window.global::<TaskShell>().set_status(msg.into());
        self.capture_status(msg);
    }

    #[cfg(test)]
    pub(super) fn status(&self) -> String { self.window.global::<TaskShell>().get_status().into() }

    pub(super) fn present(&self) {
        let front = self.quick.borrow().as_ref().map(|q| q.frame.clone());
        if let Some(frame) = front.or_else(|| self.frame.borrow().clone()) { frame.present(); }
    }

    fn set_narrow(&self, narrow: bool) {
        if self.narrow.replace(narrow) == narrow { return; }
        let shell = self.window.global::<TaskShell>();
        if narrow {
            let mut prefs = self.prefs.borrow_mut();
            prefs.hide_inspector = !shell.get_details_on();
            prefs.hide_nav = !shell.get_nav_on();
            shell.set_nav_on(false);
        } else {
            shell.set_nav_on(!self.prefs.borrow().hide_nav);
        }
        let show = self.dirty.get() || !narrow && !self.prefs.borrow().hide_inspector;
        self.detail_page.set(show);
        shell.set_details_on(show);
        self.layout();
    }

    pub(super) fn show_details(&self) {
        self.detail_page.set(true);
        self.window.global::<TaskShell>().set_details_on(true);
        self.layout();
    }

    pub(super) fn back(&self) {
        self.detail_page.set(false);
        if self.narrow.get() { self.window.global::<TaskShell>().set_details_on(false); }
        self.layout();
        self.focus_selection();
    }

    pub(super) fn layout(&self) {
        let shell = self.window.global::<TaskShell>();
        let narrow = self.narrow.get();
        let detail = self.window.global::<TaskEditor>().get_form().open
            && if narrow { self.detail_page.get() } else { shell.get_details_on() };
        shell.set_show_side(shell.get_nav_on() && !(narrow && detail));
        shell.set_show_center(!narrow || !detail);
        shell.set_show_details(detail);
        shell.set_show_back(narrow && detail || !self.positions.history.borrow().is_empty());
    }

    pub(super) fn persist(&self) {
        let Some(g) = self.gui.upgrade() else { return };
        let shell = self.window.global::<TaskShell>();
        let window = self.window.window();
        let size = window.size().to_logical(window.scale_factor());
        let mut p = self.prefs.borrow_mut();
        if window.is_visible() && size.width > 0. && !window.is_maximized() {
            p.width = size.width.round() as i32;
            p.height = size.height.round() as i32;
        }
        if !self.narrow.get() {
            let side = shell.get_show_side();
            if side { p.left = shell.get_side_width().round() as i32; }
            if window.is_visible() && shell.get_show_details() {
                let left = if side { shell.get_side_width() + 5. } else { 0. };
                p.right = (size.width - left - 5. - shell.get_details_width()).round() as i32;
            }
            p.hide_inspector = !shell.get_details_on();
        }
        if !self.narrow.get() { p.hide_nav = !shell.get_nav_on(); }
        if let Err(e) = p.save(&g.store) {
            g.status(&format!("Could not save task preferences. {e}"), true);
        }
    }

    pub(super) fn prevent_quit(&self) -> bool {
        self.persist();
        if !self.busy.get() && !self.dirty.get() { return false; }
        self.present();
        if self.quick.borrow().is_none() {
            if self.entry.borrow().is_none() { self.show_details(); }
            self.say("Finish saving or cancel the current edit before closing.");
        }
        true
    }

    pub(super) fn editing_now(&self) -> bool {
        self.drag.active() || self.picking.get() || self.inline_edit.get() || self.busy.get() || self.dirty.get()
            || !self.window.global::<TaskEditor>().get_typing().is_empty()
    }

    /// New dates each minute, and refreshes that waited for an edit to end.
    fn watch(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        thurn_app::runtime::spawn(async move {
            let mut minute = Timestamp::now().as_second() / 60;
            loop {
                thurn_app::runtime::sleep(Duration::from_millis(250)).await;
                let Some(w) = weak.upgrade() else { return };
                let now = Timestamp::now().as_second() / 60;
                if minute != now || w.refresh_deferred.get() && !w.editing_now() {
                    minute = now;
                    w.refresh();
                }
            }
        });
    }

    // Passive refreshes never replace a focused editor, even before the first
    // keystroke. Check focus again when the worker ends, and drop old reads.
    pub(super) fn refresh(self: &Rc<Self>) {
        let Some(g) = self.gui.upgrade() else { return };
        self.refresh_deferred.set(self.editing_now());
        if self.refresh_deferred.get() { return; }
        if let Err(e) = self.prefs.borrow_mut().refresh_definitions(&g.store) {
            g.set_status(&format!("Could not reload task definitions: {e}"), true);
        }
        let generation = self.next_generation();
        let (paths, cfg, weak) = (g.paths.clone(), g.cfg(), Rc::downgrade(self));
        thurn_app::runtime::spawn(async move {
            let result = thurn_app::jobs::work("task-refresh", move || {
                thurn_store::store::Store::open_reader(&paths).and_then(|s| Model::load(&s, &cfg)).map_err(|e| format!("{e:#}"))
            }).await.flatten();
            let Some(w) = weak.upgrade() else { return };
            if generation != w.refresh_generation.get() { return; }
            if w.editing_now() {
                w.refresh_deferred.set(true);
                return;
            }
            match result {
                Ok(model) => w.render(&w.selected_ids(), Some(model)),
                Err(e) => w.say(&format!("Could not load tasks · {e}")),
            }
        });
    }

    fn next_generation(&self) -> u64 {
        let next = self.refresh_generation.get().wrapping_add(1);
        self.refresh_generation.set(next);
        next
    }

    pub(super) fn reload(self: &Rc<Self>) {
        self.next_generation();
        self.refresh_deferred.set(false);
        let Some(g) = self.gui.upgrade() else { return };
        // The title and entry rows stay until Save or Cancel.
        if self.held() { return; }
        match Model::load(&g.store, &g.cfg()) {
            Ok(model) => self.render(&self.selected_ids(), Some(model)),
            Err(e) => self.say(&format!("Could not load tasks · {e:#}")),
        }
    }

    /// An edit holds the outline. The refresh runs after it.
    pub(super) fn held(&self) -> bool {
        let held = self.drag.active() || self.inline_edit.get() || self.dirty.get() || self.busy.get();
        if held { self.refresh_deferred.set(true); }
        held
    }
}
