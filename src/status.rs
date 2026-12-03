use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
static ENABLED: AtomicBool = AtomicBool::new(true);
static INFO_TO_STDERR: AtomicBool = AtomicBool::new(false);

pub fn disable() {
    ENABLED.store(false, SeqCst);
}

pub fn redirect_info_to_stderr() {
    INFO_TO_STDERR.store(true, SeqCst);
}

macro_rules! info {
    ($fmt:expr) => (crate::status::do_info(format!($fmt)));
    ($fmt:expr, $($arg:tt)*) => (crate::status::do_info(format!($fmt, $($arg)*)));
}

macro_rules! warning {
    ($fmt:expr) => (crate::status::do_warn(format!($fmt)));
    ($fmt:expr, $($arg:tt)*) => (crate::status::do_warn(format!($fmt, $($arg)*)));
}

pub fn do_info(message: String) {
    if ENABLED.load(SeqCst) {
        if INFO_TO_STDERR.load(SeqCst) {
            eprintln!("::: {message}");
        } else {
            println!("::: {message}");
        }
    }
}

pub fn do_warn(message: String) {
    if ENABLED.load(SeqCst) {
        eprintln!("!!! {message}");
    }
}

pub(crate) use info;
pub(crate) use warning;
