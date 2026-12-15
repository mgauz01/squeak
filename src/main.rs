#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

fn main() {
    init_logging();

    #[cfg(windows)]
    {
        if let Err(err) = run_windows() {
            tracing::error!("{err}");
            eprintln!("Squeak exited with error: {err}");
            std::process::exit(1);
        }
    }

    #[cfg(not(windows))]
    {
        eprintln!(
            "Squeak is a Windows tray application. \
             Run `cargo test` for portable modules. \
             (PTT min hold: {} ms, double-tap: {} ms)",
            squeak::timing::PTT_MIN_HOLD_MS,
            squeak::timing::DOUBLE_TAP_WINDOW_MS,
        );
        std::process::exit(0);
    }
}

fn init_logging() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("squeak=info,warn"));

    #[cfg(windows)]
    if let Some(file) = open_log_file() {
        let writer = std::sync::Mutex::new(file);
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_ansi(false)
            .with_writer(writer)
            .init();
        return;
    }

    tracing_subscriber::fmt().with_env_filter(filter).init();
}

/// Open `%APPDATA%\Squeak\squeak.log` in append mode, rotating to `squeak.log.old`
/// if it exceeds 512 KB so release builds with `windows_subsystem = "windows"`
/// still preserve diagnostics without growing unbounded.
#[cfg(windows)]
fn open_log_file() -> Option<std::fs::File> {
    const MAX_LOG_BYTES: u64 = 512 * 1024;
    let dir = squeak::config::config_dir();
    std::fs::create_dir_all(&dir).ok()?;
    let log_path = dir.join("squeak.log");
    if std::fs::metadata(&log_path).is_ok_and(|meta| meta.len() > MAX_LOG_BYTES) {
        let old_path = dir.join("squeak.log.old");
        let _ = std::fs::remove_file(&old_path);
        let _ = std::fs::rename(&log_path, &old_path);
    }
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)
        .ok()
}

#[cfg(windows)]
fn run_windows() -> Result<(), Box<dyn std::error::Error>> {
    let runtime = match squeak::app::AppRuntime::start() {
        Ok(runtime) => runtime,
        Err(err) => {
            if err.to_string().contains("already running") {
                eprintln!("Squeak is already running. Look for the purple tray icon (^ overflow in the taskbar).");
            } else {
                eprintln!("Squeak failed to start: {err}");
            }
            return Err(err);
        }
    };
    runtime.run()
}
