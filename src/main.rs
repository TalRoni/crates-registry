use std::time::Duration;

use anyhow::{Context, Result};

use clap::Parser;
use crates_registry::{
    download_platform_list, pack, serve_with_limits_and_shutdown, shutdown_signal,
    unpack_with_limits, Cli, Commands,
};

use itertools::Itertools;
use tracing::subscriber::set_global_default as set_global_subscriber;
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::fmt::time::SystemTime;
use tracing_subscriber::FmtSubscriber;

/// After `serve` has drained (or given up at `--shutdown-timeout`), don't
/// let leftover blocking work keep the process alive indefinitely (#69).
const RUNTIME_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(1);

fn main() -> Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("failed to build tokio runtime")?;
    let result = runtime.block_on(run());
    runtime.shutdown_timeout(RUNTIME_SHUTDOWN_TIMEOUT);
    result
}

async fn run() -> Result<()> {
    if std::env::var("RUST_LOG").is_err() {
        std::env::set_var("RUST_LOG", "info")
    }

    env_logger::init();
    let cli = Cli::parse();
    let level = match cli.verbosity {
        0 => LevelFilter::WARN,
        1 => LevelFilter::INFO,
        2 => LevelFilter::DEBUG,
        _ => LevelFilter::TRACE,
    };
    let subscriber = FmtSubscriber::builder()
        .with_max_level(level)
        .with_timer(SystemTime)
        .finish();

    set_global_subscriber(subscriber).context("failed to set tracing subscriber")?;
    match cli.command {
        Commands::Serve(serve_args) => {
            let token_file = serve_args
                .token_file
                .clone()
                .unwrap_or_else(|| serve_args.root_registry.join("token.txt"));
            let tls = serve_args.tls_config()?;
            let public_url = serve_args.effective_public_url();
            let git_limits = serve_args.git_limits();
            let connection_limits = serve_args.connection_limits();
            // Install the SIGTERM/SIGINT handlers before startup so a stop
            // request is never lost (#69).
            let shutdown = shutdown_signal()?;
            serve_with_limits_and_shutdown(
                &serve_args.root_registry,
                serve_args.binding_addr,
                public_url,
                &token_file,
                tls,
                git_limits,
                connection_limits,
                serve_args.unpack_limits.options(),
                shutdown,
                Duration::from_secs(serve_args.shutdown_timeout),
            )
            .await?
        }
        Commands::Pack(pack_args) => pack(pack_args).await?,
        Commands::PlatformsList => {
            let platforms =
                download_platform_list("https://static.rust-lang.org", "nightly").await?;
            println!(
                "available platforms:\n - {}",
                platforms.into_iter().join("\n - ")
            )
        }
        Commands::Unpack(unpack_args) => {
            unpack_with_limits(
                &unpack_args.packed_file,
                &unpack_args.root_registry,
                unpack_args.unpack_limits.options(),
            )
            .await?
        }
    };
    Ok(())
}
