//! Collect the current test thread's log records, including the exec runner's.
use std::io::{Read, Seek};
use std::sync::Mutex;

pub fn capture(f: impl FnOnce()) -> String {
    let mut file = tempfile::tempfile().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::TRACE)
        .with_writer(Mutex::new(file.try_clone().unwrap()))
        .finish();
    // The logging smoke test may already have installed the process-wide
    // bridge. Keep filtering in the subscriber so this local TRACE works too.
    let _ = tracing_log::LogTracer::init();
    log::set_max_level(log::LevelFilter::Trace);
    tracing::subscriber::with_default(subscriber, f);
    file.rewind().unwrap();
    let mut records = String::new();
    file.read_to_string(&mut records).unwrap();
    records
}
