use log::{LevelFilter, Log, Metadata, Record};

struct Logger;
static LOGGER: Logger = Logger;
use axon_kernel::debuglog::{Line, Ring};
static DEBUGLOG: axon_hal::sync::SpinLock<Ring> = axon_hal::sync::SpinLock::new(Ring::EMPTY);

pub fn snapshot(first: u64) -> Result<[u8; axon_abi::debuglog::SIZE], axon_abi::Status> {
    DEBUGLOG.lock().read(first)
}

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
            // Only explicitly exportable diagnostics enter the user-visible
            // stream. Addresses, boot arguments and user writes stay serial-only.
            if record.target() == "kernel.logd"
                && let Some(now) = crate::time::try_now()
            {
                use axon_abi::debuglog::Level;
                let level = match record.level() {
                    log::Level::Error => Level::Error,
                    log::Level::Warn => Level::Warn,
                    log::Level::Info => Level::Info,
                    log::Level::Debug => Level::Debug,
                    log::Level::Trace => Level::Trace,
                };
                let line = Line::format(*record.args());
                DEBUGLOG.lock().push(now.0, level, &line);
            }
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
