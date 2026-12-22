use std::{net::SocketAddr, path::PathBuf};

use clap::{Parser, Subcommand};
use eyre::Context as _;
use irys_packing_worker::worker::start_worker;
use irys_types::remote_packing::PackingWorkerConfig;
use irys_utils::{listener::create_listener, shutdown::setup_panic_hook};
use tokio::sync::mpsc::channel;
use tracing::debug;
use tracing_error::ErrorLayer;
use tracing_subscriber::{
    EnvFilter,
    fmt::{self, SubscriberBuilder},
    layer::SubscriberExt as _,
    util::SubscriberInitExt as _,
};

fn init_tracing() {
    if std::env::var_os("RUST_BACKTRACE").is_none() {
        // SAFETY: called once at process startup before spawning background threads.
        unsafe { std::env::set_var("RUST_BACKTRACE", "full") };
    }
    let _ = SubscriberBuilder::default()
        .with_env_filter(EnvFilter::from_default_env())
        .with_span_events(fmt::format::FmtSpan::NONE)
        .finish()
        .with(ErrorLayer::default())
        .try_init();
    let _ = setup_panic_hook();
}

#[derive(Debug, Parser, Clone)]
pub struct IrysCli {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Subcommand, Clone)]
pub enum Commands {
    #[command(name = "start")]
    Start {},
    // TODO: add a `Bench` subcommand
}

fn main() -> eyre::Result<()> {
    init_tracing();

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(async_main())
}

async fn async_main() -> eyre::Result<()> {
    let cli = IrysCli::try_parse()?;

    let config_path = std::env::var("CONFIG")
        .unwrap_or_else(|_| "packing-worker.toml".to_owned())
        .parse::<PathBuf>()
        .expect("file path to be valid");

    debug!("Loading config from {:?}", &config_path);
    let config = std::fs::read_to_string(&config_path)
        .map(|config_file| {
            toml::from_str::<PackingWorkerConfig>(&config_file).expect("invalid config file")
        })
        .wrap_err_with(|| {
            format!("Unable to read packing worker config file from {config_path:?}")
        })?;
    match cli.command {
        Commands::Start {} => {
            let (_tx, rx) = channel::<irys_types::ShutdownReason>(1);
            let addr: SocketAddr = format!("{}:{}", config.bind_addr, config.bind_port).parse()?;
            let listener = create_listener(addr)?;
            start_worker(config, listener, rx).await?
        }
    }

    Ok(())
}
