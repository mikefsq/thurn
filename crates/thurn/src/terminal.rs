//! Display commands print one sanitized line at a time. Bodies and exports have explicit output paths.

macro_rules! terminal_println {
    () => { ::std::println!() };
    ($($arg:tt)+) => { ::std::println!("{}", thurn_core::terminal_text(&format!($($arg)+), false)) };
}
macro_rules! terminal_print {
    ($($arg:tt)+) => { ::std::print!("{}", thurn_core::terminal_text(&format!($($arg)+), false)) };
}
macro_rules! terminal_eprintln {
    ($($arg:tt)+) => { ::std::eprintln!("{}", thurn_core::terminal_text(&format!($($arg)+), false)) };
}
pub(crate) use terminal_eprintln as eprintln;
pub(crate) use terminal_print as print;
pub(crate) use terminal_println as println;

/// Preserve text exports byte for byte in pipes and files.
pub(crate) fn export(text: &str) {
    use std::io::IsTerminal;
    if std::io::stdout().is_terminal() {
        std::print!("{}", thurn_core::terminal_text(text, true));
    } else {
        std::print!("{text}");
    }
}
