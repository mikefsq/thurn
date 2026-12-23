//! Plain text on the system clipboard.
use crate::ui::dialogs::Clipboard;

pub fn copy_text(text: &str) {
    match Clipboard::new() {
        Ok(c) => { c.set_text(text.into()); c.invoke_copy(); }
        Err(e) => log::error!("cannot reach clipboard: {e}"),
    }
}

/// "" when it holds no text.
pub fn text() -> String {
    Clipboard::new().map(|c| { c.invoke_paste(); c.get_text().into() }).unwrap_or_default()
}
