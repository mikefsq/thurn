//! Reader policy shared by detached messages, the main window and file previews.
use crate::{
    App,
    store::{Row, SEEN},
};

pub fn for_file(name: &str) -> bool {
    matches!(
        name,
        "headers" | "source" | "print" | "export-pdf" | "save-messages" | "save-attachments"
    )
}

pub fn for_message(name: &str) -> bool {
    for_file(name)
        || name.starts_with("tag-")
        || matches!(
            name,
            "reply"
                | "reply-all"
                | "reply-list"
                | "forward"
                | "browser"
                | "archive"
                | "delete"
                | "junk"
                | "links"
                | "forward-attached"
                | "edit-new"
                | "redirect"
                | "add-sender"
                | "toggle-read"
                | "toggle-flag"
                | "flag-color"
                | "set-priority"
                | "move"
                | "move-again"
                | "mute"
                | "block"
                | "copy"
                | "send-again"
                | "select-thread"
                | "open-window"
                | "open-conversation"
                | "rule-from-message"
                | "task-from-message"
                | "apply-rules"
        )
}

impl App {
    pub fn current_message(&self, shown: &Row) -> anyhow::Result<Option<Row>> {
        if shown.id < 0 {
            return Ok(Some(shown.clone()));
        }
        Ok(self
            .store
            .row(shown.id)?
            .filter(|now| now.folder_id == shown.folder_id && now.message_id == shown.message_id))
    }

    pub fn mark_shown_read(&self, shown: &Row) {
        if shown.id >= 0
            && let Ok(Some(row)) = self.current_message(shown)
            && row.flags & SEEN == 0
        {
            self.set_flags(vec![row], SEEN, true);
        }
    }
}

#[test]
fn file_actions_are_read_only_and_link_hosts_must_match() {
    assert!(for_file("save-attachments") && for_message("save-attachments"));
    assert!(!for_file("delete") && for_message("delete"));
    let mut link = thurn_render::links::inspect(1, "Site", "https://example.org/page");
    assert!(link.is_web_target());
    link.target = "https://other.example.org/page".into();
    assert!(!link.is_web_target());
    link.target = "file:///tmp/report".into();
    assert!(!link.is_web_target());
}
