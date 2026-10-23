use log::{LevelFilter, Log, Metadata, Record};

struct Logger;
static LOGGER: Logger = Logger;

pub fn init(cmdline: &str) {
    let level = cmdline
        .split_whitespace()
        .find_map(|arg| arg.strip_prefix("log="))
        .and_then(|s| s.parse::<LevelFilter>().ok())
        .unwrap_or(LevelFilter::Info);
    log::set_logger(&LOGGER).expect("logger already initialized");
    log::set_max_level(level);
}

impl Log for Logger {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.level() <= log::max_level()
    }
    fn log(&self, record: &Record<'_>) {
        if self.enabled(record.metadata()) {
            axon_hal::pl011::print(format_args!("[{:5}] {}\n", record.level(), record.args()));
        }
    }
    fn flush(&self) {}
}

#[macro_export]
macro_rules! kprint {
    ($($arg:tt)*) => { axon_hal::pl011::print(format_args!($($arg)*)) };
}
#[macro_export]
macro_rules! kprintln {
    () => { $crate::kprint!("\n") };
    ($($arg:tt)*) => { $crate::kprint!("{}\n", format_args!($($arg)*)) };
}
