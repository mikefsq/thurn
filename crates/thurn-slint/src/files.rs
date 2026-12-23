//! Native file dialogs. Paths come back on the main thread, None after Cancel.
use crate::{Gui, windows::Frame};
use std::{path::{Path, PathBuf}, rc::Rc};

// Tests replace the dialogs. Without this Cargo calls rfd unused there.
#[cfg(test)]
use rfd as _;

/// Label and extensions without a dot, such as ("Calendars", &["ics"]).
pub type Filter<'a> = (&'a str, &'a [&'a str]);

#[cfg(test)]
thread_local! {
    /// Answers for the next dialogs in a test, oldest first.
    pub static ANSWERS: std::cell::RefCell<std::collections::VecDeque<Vec<PathBuf>>> = Default::default();
}

impl Gui {
    #[cfg(test)]
    fn answer(&self) -> Vec<PathBuf> { ANSWERS.with_borrow_mut(|a| a.pop_front()).expect("a test must queue a file answer") }

    #[cfg(not(test))]
    fn dialog(&self, parent: Option<&Rc<Frame>>, title: &str, filters: &[Filter<'_>]) -> rfd::AsyncFileDialog {
        let mut dialog = rfd::AsyncFileDialog::new().set_title(title);
        if let Some(parent) = parent { dialog = dialog.set_parent(&parent.handle()); }
        for (name, extensions) in filters { dialog = dialog.add_filter(*name, extensions); }
        dialog
    }

    #[cfg(not(test))]
    pub async fn pick_file(&self, parent: Option<&Rc<Frame>>, title: &str, filters: &[Filter<'_>]) -> Option<PathBuf> {
        Some(self.dialog(parent, title, filters).pick_file().await?.path().into())
    }

    #[cfg(not(test))]
    pub async fn pick_files(&self, parent: Option<&Rc<Frame>>, title: &str, filters: &[Filter<'_>]) -> Vec<PathBuf> {
        self.dialog(parent, title, filters).pick_files().await.unwrap_or_default().iter().map(|f| f.path().into()).collect()
    }

    #[cfg(not(test))]
    pub async fn pick_folder(&self, parent: Option<&Rc<Frame>>, title: &str, start: Option<&Path>) -> Option<PathBuf> {
        let mut dialog = self.dialog(parent, title, &[]);
        if let Some(start) = start { dialog = dialog.set_directory(start); }
        Some(dialog.pick_folder().await?.path().into())
    }

    /// The dialog itself asks before it replaces a file.
    #[cfg(not(test))]
    pub async fn save_file(&self, parent: Option<&Rc<Frame>>, title: &str, name: &str, filters: &[Filter<'_>]) -> Option<PathBuf> {
        Some(self.dialog(parent, title, filters).set_file_name(name).save_file().await?.path().into())
    }

    /// Save dialog for mail and event files. Starts in the download folder.
    #[cfg(not(test))]
    pub async fn save_download(&self, parent: Option<&Rc<Frame>>, title: &str, name: &str) -> Option<PathBuf> {
        let dialog = self.dialog(parent, title, &[]).set_directory(thurn_store::attachments::download_dir());
        Some(dialog.set_file_name(name).save_file().await?.path().into())
    }

    #[cfg(test)]
    pub async fn pick_file(&self, _: Option<&Rc<Frame>>, _: &str, _: &[Filter<'_>]) -> Option<PathBuf> { self.answer().pop() }
    #[cfg(test)]
    pub async fn pick_files(&self, _: Option<&Rc<Frame>>, _: &str, _: &[Filter<'_>]) -> Vec<PathBuf> { self.answer() }
    #[cfg(test)]
    pub async fn pick_folder(&self, _: Option<&Rc<Frame>>, _: &str, _: Option<&Path>) -> Option<PathBuf> { self.answer().pop() }
    #[cfg(test)]
    pub async fn save_file(&self, _: Option<&Rc<Frame>>, _: &str, _: &str, _: &[Filter<'_>]) -> Option<PathBuf> { self.answer().pop() }
    #[cfg(test)]
    pub async fn save_download(&self, _: Option<&Rc<Frame>>, _: &str, _: &str) -> Option<PathBuf> { self.answer().pop() }
}
