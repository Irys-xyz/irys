use chrono::{SecondsFormat, Utc};
use irys_types::ShutdownReason;
use std::panic;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tracing::warn;

static PANIC_OCCURRED: AtomicBool = AtomicBool::new(false);

/// Returns `true` if the custom panic hook has fired in this process.
pub fn panic_occurred() -> bool {
    PANIC_OCCURRED.load(Ordering::SeqCst)
}

#[cfg(feature = "telemetry")]
use std::backtrace::Backtrace;

/// Maximum time allowed for graceful shutdown before forcing process abort.
pub const GRACEFUL_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(45);

/// Spawns a watchdog thread that aborts the process after `GRACEFUL_SHUTDOWN_TIMEOUT`.
pub fn spawn_shutdown_watchdog(reason: ShutdownReason) -> std::thread::JoinHandle<()> {
    spawn_shutdown_watchdog_with(GRACEFUL_SHUTDOWN_TIMEOUT, reason, std::process::abort)
}

pub(crate) fn spawn_shutdown_watchdog_with<R>(
    timeout: Duration,
    reason: ShutdownReason,
    on_timeout: impl FnOnce() -> R + Send + 'static,
) -> std::thread::JoinHandle<()> {
    warn!(
        timeout_secs = timeout.as_secs(),
        %reason,
        "Shutdown initiated, watchdog will force exit if not complete in time"
    );
    std::thread::spawn(move || {
        std::thread::sleep(timeout);
        eprintln!(
            "\x1b[1;31mGraceful shutdown timeout after {:?} (reason: {}), forcing exit\x1b[0m",
            timeout, reason
        );
        let _ = on_timeout();
    })
}

pub(crate) fn format_panic_timestamp() -> String {
    // get current timestamp in RFC3339 format with microseconds and Z suffix to match `tracing`
    Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true)
}

pub(crate) fn log_panic_details(
    timestamp: &str,
    panic_message: &str,
    location: Option<(&str, u32, u32)>,
) {
    // Log panic to OpenTelemetry with structured fields
    let panic_message_clean = panic_message.replace('\n', " | ");

    // Capture backtrace if telemetry is enabled, otherwise empty string
    #[cfg(feature = "telemetry")]
    let backtrace_str = Backtrace::force_capture().to_string().replace('\n', " | ");
    #[cfg(not(feature = "telemetry"))]
    let backtrace_str = String::new();

    if let Some((file, line, column)) = location {
        tracing::error!(
            timestamp = %timestamp,
            panic.message = %panic_message_clean,
            panic.file = %file,
            panic.line = line,
            panic.column = column,
            panic.backtrace = %backtrace_str,
            "PANIC OCCURRED - Process will abort"
        );
    } else {
        tracing::error!(
            timestamp = %timestamp,
            panic.message = %panic_message_clean,
            panic.backtrace = %backtrace_str,
            "PANIC OCCURRED (no location) - Process will abort"
        );
    }
}

pub fn setup_panic_hook() -> eyre::Result<()> {
    color_eyre::install()?;

    let original_hook = panic::take_hook();
    panic::set_hook(Box::new(move |panic_info| {
        PANIC_OCCURRED.store(true, Ordering::SeqCst);
        let timestamp = format_panic_timestamp();
        let panic_message = panic_info.to_string();
        let location = panic_info
            .location()
            .map(|loc| (loc.file(), loc.line(), loc.column()));

        log_panic_details(&timestamp, &panic_message, location);

        // Flush OpenTelemetry before calling original hook
        #[cfg(feature = "telemetry")]
        {
            if crate::flush_telemetry().is_ok() {
                // Give batch processor time to send data
                std::thread::sleep(std::time::Duration::from_secs(2));
            }
        }

        // Print to stderr for immediate console visibility
        eprintln!("\x1b[1;31m[{timestamp}] Panic occurred:\x1b[0m");

        // Call the original panic hook for full backtrace
        original_hook(panic_info);

        eprintln!("\x1b[1;31mPanic occurred, Aborting process\x1b[0m");

        // Trigger SIGINT for orderly shutdown
        let _ = nix::sys::signal::kill(nix::unistd::Pid::this(), nix::sys::signal::Signal::SIGINT);

        // Spawn watchdog thread to force exit if graceful shutdown hangs
        spawn_shutdown_watchdog(ShutdownReason::FatalError("panic".to_string()));
    }));

    Ok(())
}
