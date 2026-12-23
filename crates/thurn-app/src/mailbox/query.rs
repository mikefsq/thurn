//! The search query and title of the current view.
use super::View;
use crate::App;

impl App {
    /// Typed text, active filter terms, and what the view itself limits to.
    pub fn search_query<'a>(&self, text: &str, filters: impl Iterator<Item = &'a str>) -> String {
        let mut q = self.cfg().resolve_search(text.trim());
        for term in filters {
            q.push(' ');
            q.push_str(term);
        }
        if let View::Flagged(color) = self.view.get() {
            match color {
                None => q.insert_str(0, "is:flagged "),
                Some(c) => q.insert_str(0, &format!("flag:{} ", c.name())),
            }
        }
        if let View::Vip(id) = self.view.get() {
            q.insert_str(0, "is:vip ");
            if id != 0 {
                let vips = self.folder_state.vips.borrow();
                let address = vips.iter().find(|v| v.id == id).map_or("", |v| v.address.as_str());
                q.insert_str(0, &format!(r#"from-address:"{address}" "#));
            }
        }
        q.trim().to_string()
    }

    /// Empty for a real folder. The list already holds folder names.
    pub fn view_label(&self) -> String {
        match self.view.get() {
            View::Unified(u) => u.label.to_owned(),
            View::Flagged(None) => "Flagged".into(),
            View::Flagged(Some(color)) => format!("Flagged · {}", color.name()),
            View::Vip(id) => self.folder_state.vips.borrow().iter().find(|v| v.id == id)
                .map(|v| v.address.clone()).unwrap_or_else(|| "VIP".into()),
            View::Folder(_) => String::new(),
        }
    }
}
