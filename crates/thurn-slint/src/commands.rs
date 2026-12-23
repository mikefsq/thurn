//! Named commands behind menus, buttons and shortcuts. Names equal the GTK action names.
use crate::Gui;
use std::{cell::{Cell, RefCell}, collections::HashMap, rc::Rc};

type Run = Rc<dyn Fn(&Rc<Gui>, &str)>;
type Checked = Box<dyn Fn(&Gui, &str) -> bool>;

#[derive(Default)]
struct Command { run: Option<Run>, off: bool, checked: Option<Checked> }

#[derive(Default)]
pub struct Commands {
    all: RefCell<HashMap<String, Command>>,
    rev: Cell<i32>,
}

impl Commands {
    /// `run` gets the target, or "" for a plain command.
    pub fn add(&self, name: impl Into<String>, run: impl Fn(&Rc<Gui>, &str) + 'static) {
        self.all.borrow_mut().entry(name.into()).or_default().run = Some(Rc::new(run));
    }

    /// Checkmark or radio state in menus. `checked` gets the item's target.
    pub fn check(&self, name: impl Into<String>, checked: impl Fn(&Gui, &str) -> bool + 'static) {
        self.all.borrow_mut().entry(name.into()).or_default().checked = Some(Box::new(checked));
    }

    pub fn enabled(&self, name: &str) -> bool {
        self.all.borrow().get(name).is_some_and(|c| c.run.is_some() && !c.off)
    }

    pub fn rev(&self) -> i32 { self.rev.get() }

    #[cfg(test)]
    pub fn names(&self) -> Vec<String> {
        let mut names: Vec<_> = self.all.borrow().iter().filter(|(_, c)| c.run.is_some()).map(|(n, _)| n.clone()).collect();
        names.sort();
        names
    }
}

impl Gui {
    pub fn run(&self, name: &str, target: &str) {
        let run = self.commands.all.borrow().get(name).filter(|c| !c.off).and_then(|c| c.run.clone());
        match run {
            Some(run) => run(&self.rc(), target),
            None => log::warn!("command {name} is missing or off"),
        }
    }

    pub fn enable(&self, name: &str, on: bool) {
        let changed = {
            let mut all = self.commands.all.borrow_mut();
            let command = all.entry(name.into()).or_default();
            std::mem::replace(&mut command.off, !on) == on
        };
        if changed { self.commands_changed(); }
    }

    pub fn checked(&self, name: &str, target: &str) -> bool {
        self.commands.all.borrow().get(name).and_then(|c| c.checked.as_ref()).is_some_and(|c| c(self, target))
    }

    /// Call after anything behind a `check` answer changed. Every open window asks again.
    pub fn commands_changed(&self) {
        self.commands.rev.set(self.commands.rev.get() + 1);
        self.frames.restyle(self);
    }
}
