//! The desktop's log: every `log::` record from shows-core and this crate, written
//! as the estate's one log line (romaine-life/logline, AHT-204):
//!
//! ```text
//! 2026-11-26T14:02:11.408-08:00 pid=1234 info "database S:\\shows.db reachable again" target=shows_core::replica
//! ```
//!
//! Release builds append to `%APPDATA%\shows\shows.log`, which log-ship sends to the
//! NAS's pile; debug builds write to stderr, so `cargo run` shows it live. Info and
//! above are written; debug and trace records are dropped, as `info` filtered them
//! before. A message carries error text from SQLite, mpv, Windows and the share, so it
//! is masked with `logline::redact` before it is written.

use std::io::Write as _;
use std::path::PathBuf;

/// Where the lines go.
enum Sink {
    File(logline::Logger),
    Stderr,
}

pub struct Log {
    sink: Sink,
}

impl Log {
    /// The log at `path`.
    pub fn file(path: impl Into<PathBuf>) -> Log {
        Log {
            sink: Sink::File(logline::Logger::open_file(path)),
        }
    }

    pub fn stderr() -> Log {
        Log { sink: Sink::Stderr }
    }

    /// Makes this the process's logger.
    pub fn install(self) {
        if log::set_logger(Box::leak(Box::new(self))).is_ok() {
            log::set_max_level(log::LevelFilter::Info);
        }
    }
}

/// The line's level: logline has info, warn and error.
fn level(level: log::Level) -> Option<logline::Level> {
    match level {
        log::Level::Error => Some(logline::Level::Error),
        log::Level::Warn => Some(logline::Level::Warn),
        log::Level::Info => Some(logline::Level::Info),
        log::Level::Debug | log::Level::Trace => None,
    }
}

impl log::Log for Log {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        level(metadata.level()).is_some()
    }

    fn log(&self, record: &log::Record<'_>) {
        let Some(level) = level(record.level()) else {
            return;
        };
        let message = logline::redact(&record.args().to_string());
        let target = record.target();
        let fields: [(&str, &dyn std::fmt::Display); 1] = [("target", &target)];
        match &self.sink {
            Sink::File(logger) => logger.log(level, &message, &fields),
            Sink::Stderr => {
                let now = chrono::Local::now().fixed_offset();
                let line = logline::format(now, std::process::id(), level, &message, &fields);
                let _ = writeln!(std::io::stderr(), "{line}");
            }
        }
    }

    fn flush(&self) {}
}

#[cfg(test)]
mod tests {
    use super::Log;
    use log::Log as _;

    #[test]
    fn records_are_standard_lines_masked_and_filtered() {
        let path = std::env::temp_dir().join(format!("shows-log-test-{}.log", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let log = Log::file(&path);
        let write = |level, args: std::fmt::Arguments<'_>| {
            log.log(
                &log::Record::builder()
                    .level(level)
                    .target("shows_core::replica")
                    .args(args)
                    .build(),
            )
        };
        write(log::Level::Info, format_args!("playlist selected: Evening"));
        write(
            log::Level::Error,
            format_args!("database S:\\shows.db unreachable: open failed\nretrying"),
        );
        write(
            log::Level::Warn,
            format_args!("OBS activate active=true fetch https://x/?token=abc123 failed"),
        );
        write(log::Level::Debug, format_args!("resume position not saved"));

        let text = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        let entries: Vec<logline::Entry> = text
            .lines()
            .map(|line| logline::parse(line).unwrap_or_else(|e| panic!("{line}: {e}")))
            .collect();
        assert_eq!(entries.len(), 3, "{text}");

        assert_eq!(entries[0].level, logline::Level::Info);
        assert_eq!(entries[0].message, "playlist selected: Evening");
        assert_eq!(
            entries[0].fields,
            vec![("target".to_string(), "shows_core::replica".to_string())]
        );
        assert_eq!(entries[0].pid, std::process::id());

        assert_eq!(entries[1].level, logline::Level::Error);
        assert_eq!(
            entries[1].message,
            "database S:\\shows.db unreachable: open failed | retrying"
        );

        assert_eq!(entries[2].level, logline::Level::Warn);
        assert_eq!(
            entries[2].message,
            "OBS activate active=true fetch https://x/?token=*** failed"
        );
    }
}
