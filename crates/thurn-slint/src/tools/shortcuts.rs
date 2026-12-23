//! Every keyboard shortcut. Menus and the help window must agree with this table.
use slint::Keys;

/// Command, keys and label. An empty command marks a single key that the message list handles.
/// Keys are parts of `slint::Keys`, so Control is Command on macOS.
pub type Shortcut = (&'static str, &'static [&'static str], &'static str);

pub const SHORTCUTS: &[(&str, &[Shortcut])] = &[
    ("Messages", &[
        ("compose", &["Control N"], "New message"),
        ("reply", &["Control R"], "Reply"),
        ("reply-all", &["Control Shift R"], "Reply all"),
        ("reply-list", &["Control Shift L"], "Reply to list"),
        ("forward", &["Control L"], "Forward"),
        ("edit-new", &["Control E"], "Edit as new / Send again"),
        // macOS keeps Command+M for Minimize.
        #[cfg(target_os = "macos")]
        ("toggle-read", &["Meta M"], "Mark read or unread"),
        #[cfg(not(target_os = "macos"))]
        ("toggle-read", &["Control M"], "Mark read or unread"),
        ("toggle-flag", &["Control J"], "Toggle flag"),
        ("move", &["Control Shift M"], "Move to…"),
        ("move-again", &["Control Alt M"], "Move again"),
        ("source", &["Control U"], "Message source"),
        ("save-messages", &["Control S"], "Save as"),
        ("print", &["Control P"], "Print"),
        ("", &["A"], "Archive"),
        ("", &["Delete"], "Move to Trash"),
        ("", &["J"], "Move to Spam"),
        ("", &["K"], "Mute thread"),
        ("", &["M"], "Read / unread"),
        ("", &["S"], "Flag"),
        ("", &["1 … 9, 0"], "Apply a tag or clear all tags"),
    ]),
    ("Navigation", &[
        ("find", &["Control K", "Control Shift F"], "Search messages"),
        ("find-message", &["Control F"], "Find in message"),
        ("find-next", &["Control G", "F3"], "Find next"),
        ("find-prev", &["Control Shift G", "Shift F3"], "Find previous"),
        ("go-back", &["Alt LeftArrow"], "Back"),
        ("go-forward", &["Alt RightArrow"], "Forward"),
        ("folder-prev", &["Control ["], "Previous folder"),
        ("folder-next", &["Control ]"], "Next folder"),
        ("", &["Shift+F10"], "Open folder or message menu"),
        ("", &["Alt+↑ / Alt+↓"], "Move selected account up / down"),
        ("", &["F8"], "Focus pane divider"),
        ("", &["N / P"], "Next / previous unread"),
        ("", &["F / B or ] / ["], "Next / previous message"),
    ]),
    ("Editing", &[
        ("edit-undo", &["Control Z"], "Undo"),
        ("edit-redo", &["Control Shift Z", "Control Y"], "Redo"),
        ("edit-cut", &["Control X"], "Cut"),
        ("edit-copy", &["Control C"], "Copy"),
        ("edit-paste", &["Control V"], "Paste"),
        ("paste-quote", &["Control Shift V"], "Paste as a quotation while composing"),
        ("edit-select-all", &["Control A"], "Select all"),
    ]),
    ("Windows", &[
        ("sync", &["F5"], "Get new messages"),
        ("settings", &["Control ,"], "Settings"),
        ("open-file", &["Control O"], "Open file"),
        #[cfg(target_os = "macos")]
        ("minimize", &["Control M"], "Minimize"),
        ("close-window", &["Control W"], "Close window"),
        ("zoom-in", &["Control Plus", "Control ="], "Zoom in"),
        ("zoom-out", &["Control -"], "Zoom out"),
        ("zoom-reset", &["Control 0"], "Reset zoom"),
        ("new-event", &["Control I"], "New event"),
        ("new-task", &["Control D"], "New task"),
        ("address-book", &["Control Shift B"], "Address book"),
        ("calendar", &["Control Shift C"], "Calendar"),
        ("shortcuts", &["Control Shift? ?", "F1"], "Keyboard shortcuts"),
        ("quit", &["Control Q"], "Quit"),
    ]),
];

fn shown(command: &str, key: &str) -> String {
    if command.is_empty() { return key.into(); }
    let keys = Keys::from_parts(key.split(' ')).expect("valid shortcut").to_string();
    keys.replace("LeftArrow", "←").replace("RightArrow", "→")
}

/// Groups with (keys, label) lines that contain every word of the query.
pub fn matching(query: &str) -> Vec<(&'static str, Vec<(String, &'static str)>)> {
    let query = query.to_lowercase();
    SHORTCUTS.iter().map(|&(group, items)| (group, items.iter().filter_map(|&(command, keys, label)| {
        let mut all: Vec<String> = keys.iter().map(|key| key.to_string()).collect();
        // The Control key works like Command, but not for Minimize.
        if cfg!(target_os = "macos") && command != "minimize" {
            all.extend(keys.iter().filter(|key| key.starts_with("Control ")).map(|key| key.replacen("Control", "Meta", 1)));
        }
        let names = all.iter().map(|key| shown(command, key)).collect::<Vec<_>>().join(" / ");
        let text = format!("{group} {label} {names} {}", keys.join(" ")).to_lowercase();
        query.split_whitespace().all(|word| text.contains(word)).then_some((names, label))
    }).collect::<Vec<_>>())).filter(|(_, items)| !items.is_empty()).collect()
}
