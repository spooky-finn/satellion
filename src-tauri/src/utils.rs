use std::time::{Duration, Instant};

pub use crate::sys::clock::unix_seconds as now;

/// Throttler that only allows action every `interval`.
pub struct Throttler {
    last_emit: Instant,
    interval: Duration,
}

impl Throttler {
    pub fn new(interval: Duration) -> Self {
        Self {
            last_emit: Instant::now() - interval, // allow immediate first emit
            interval,
        }
    }

    /// Returns true if enough time has passed and updates the last_emit.
    pub fn should_emit(&mut self) -> bool {
        if self.last_emit.elapsed() >= self.interval {
            self.last_emit = Instant::now();
            true
        } else {
            false
        }
    }
}

pub mod tracing {
    #[cfg(debug_assertions)]
    use std::fmt;

    #[cfg(debug_assertions)]
    use tracing_subscriber::fmt::time::FormatTime;
    use tracing_subscriber::{EnvFilter, FmtSubscriber};

    pub fn init() {
        #[cfg(debug_assertions)]
        struct LocalTimeOnly;

        #[cfg(debug_assertions)]
        impl FormatTime for LocalTimeOnly {
            fn format_time(
                &self,
                w: &mut tracing_subscriber::fmt::format::Writer<'_>,
            ) -> fmt::Result {
                let now = chrono::Local::now();
                write!(w, "{}", now.format("%H:%M:%S"))
            }
        }

        let env_filter =
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));

        #[cfg(debug_assertions)]
        {
            let subscriber = FmtSubscriber::builder()
                .with_timer(LocalTimeOnly)
                .compact()
                .with_env_filter(env_filter.clone())
                .finish();

            tracing::subscriber::set_global_default(subscriber)
                .expect("setting default subscriber failed");
        }

        #[cfg(not(debug_assertions))]
        {
            use tracing_appender::rolling::{RollingFileAppender, Rotation};

            let app = crate::sys::paths::logs_dir();
            std::fs::create_dir_all(&app).expect("failed to create logs directory");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&app, std::fs::Permissions::from_mode(0o700))
                    .expect("failed to restrict logs directory");
            }
            let file_appender = RollingFileAppender::builder()
                .rotation(Rotation::DAILY)
                .filename_prefix("satellion-events")
                .max_log_files(7)
                .build(app)
                .expect("failed to initialize logging");

            let (non_blocking, guard) = tracing_appender::non_blocking(file_appender);
            // Leak the guard to keep the writer alive for the app lifetime
            let _ = Box::leak(Box::new(guard));

            let subscriber = FmtSubscriber::builder()
                .compact()
                .with_env_filter(env_filter)
                .with_writer(non_blocking)
                .finish();

            tracing::subscriber::set_global_default(subscriber)
                .expect("setting default subscriber failed");
        }
    }

    pub fn init_test(level: &str) {
        let subscriber = FmtSubscriber::builder()
            .without_time()
            .compact()
            .with_env_filter(EnvFilter::new(level))
            .finish();

        let _ = tracing::subscriber::set_global_default(subscriber);
    }
}
