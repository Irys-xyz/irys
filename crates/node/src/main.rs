use irys_chain::{IrysNode, utils::load_config};
use irys_types::ShutdownReason;
use irys_utils::{
    install_metrics_recorder,
    shutdown::{setup_panic_hook, spawn_shutdown_watchdog},
};
use tracing::{error, info, level_filters::LevelFilter};
use tracing_error::ErrorLayer;
use tracing_subscriber::{
    EnvFilter, Registry, layer::SubscriberExt as _, util::SubscriberInitExt as _,
};

#[cfg(feature = "telemetry")]
use irys_utils::init_telemetry;

#[global_allocator]
static ALLOC: reth_cli_util::allocator::Allocator = reth_cli_util::allocator::new_allocator();

#[tokio::main]
#[tracing::instrument(level = "trace", skip_all)]
async fn main() -> eyre::Result<()> {
    // IMPORTANT: Must run before any code that calls `get_version()` (e.g. handshake defaults).
    // The OnceLock is set-once, so late initialization panics.
    irys_types::init_version(
        irys_chain::PKG_VERSION,
        env!("GIT_SHA"),
        env!("GIT_HAS_TAG")
            .parse()
            .expect("GIT_HAS_TAG must be 'true' or 'false'"),
        env!("GIT_DIRTY")
            .parse()
            .expect("GIT_DIRTY must be 'true' or 'false'"),
    );

    // Load .env file if present (silently ignore if not found)
    let _ = dotenvy::dotenv();

    if cfg!(debug_assertions) {
        eprintln!(
            "WARNING: Running a debug build. Performance will be degraded. RECOMPILE WITH --release for production use."
        );
    }

    // Enable backtraces unless a RUST_BACKTRACE value has already been explicitly provided.
    if std::env::var_os("RUST_BACKTRACE").is_none() {
        unsafe { std::env::set_var("RUST_BACKTRACE", "full") };
    }

    // Must run before any DB opens — see `install_metrics_recorder` docs.
    install_metrics_recorder();

    #[cfg(feature = "telemetry")]
    {
        let telemetry_enabled = std::env::var("ENABLE_TELEMETRY")
            .map(|v| v.eq_ignore_ascii_case("true") || v == "1")
            .unwrap_or(false)
            || std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT")
                .map(|v| !v.is_empty())
                .unwrap_or(false);

        if telemetry_enabled {
            init_telemetry()?;
            info!("Telemetry enabled, OpenTelemetry initialized");
        } else {
            init_tracing().expect("initializing tracing should work");
            info!("Telemetry not enabled, using standard tracing");
        }
    }
    #[cfg(not(feature = "telemetry"))]
    {
        init_tracing().expect("initializing tracing should work");
    }

    setup_panic_hook().expect("custom panic hook installation to succeed");
    reth_cli_util::sigsegv_handler::install();
    // load the config
    let config = load_config()?;

    if config.run_mode.is_test() {
        eprintln!(
            "WARNING: run_mode is set to Test. Durability and performance settings are optimized for testing, not production. If this is unintentional, check your node configuration."
        );
    }

    // start the node
    info!(
        node_version = %irys_types::get_version(),
        "starting irys node, mode: {:?}",
        &config.node_mode
    );
    let (config, http_listener, gossip_listener) = IrysNode::bind_listeners(config)?;
    let handle = IrysNode::new_with_listeners(config, http_listener, gossip_listener)?
        .start()
        .await?;
    // A non-mining node still runs the VDF where it can: a local step count
    // that tracks the chain reduces the parallel VDF work block validation has
    // to do. It just never mines partitions. `vdf_free_run` is false only when
    // the startup benchmark found this machine too slow for that to pay off, in
    // which case the node follows the chain from fast-forward steps.
    if handle.vdf_free_run {
        handle.start_vdf();
    }
    if handle.config.node_config.node_mode.mines() {
        handle.set_partition_mining(true)?;
    }

    // Await lifecycle task completion asynchronously
    // Brief non-contended lock to extract the JoinHandle.
    // std::sync::Mutex is intentional: held only for .take(), no contention.
    let lifecycle_handle = handle.lifecycle_handle.lock().unwrap().take();
    let shutdown_reason = match lifecycle_handle {
        Some(jh) => match jh.await {
            Ok(reason) => reason,
            Err(e) => {
                error!("Lifecycle task panicked: {:?}", e);
                ShutdownReason::FatalError("Lifecycle task panicked".to_string())
            }
        },
        None => {
            error!("Lifecycle handle was None");
            ShutdownReason::FatalError("Lifecycle handle was None".to_string())
        }
    };

    // Spawn watchdog thread to force exit if graceful shutdown hangs
    spawn_shutdown_watchdog(shutdown_reason.clone());

    let reason_is_abnormal = shutdown_reason.is_abnormal();
    let exit_reason = shutdown_reason.to_string();
    handle.stop(shutdown_reason).await;

    let panic_occurred = irys_utils::shutdown::panic_occurred();
    if reason_is_abnormal || panic_occurred {
        let reported_reason = if !reason_is_abnormal && panic_occurred {
            "panic"
        } else {
            exit_reason.as_str()
        };
        eyre::bail!("irys node exited abnormally: {reported_reason}");
    }

    Ok(())
}

fn init_tracing() -> eyre::Result<()> {
    let filter = EnvFilter::builder()
        .with_default_directive(LevelFilter::INFO.into())
        .from_env()?;

    Registry::default()
        .with(filter)
        .with(ErrorLayer::default())
        .with(irys_utils::mdbx_lock_metrics_layer())
        .with(irys_utils::make_fmt_layer())
        .init();

    Ok(())
}
