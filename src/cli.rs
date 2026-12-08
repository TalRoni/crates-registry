use std::{net::SocketAddr, path::PathBuf, str::FromStr};

use clap::{Args, Parser, Subcommand};

#[derive(Parser)]
#[command(author, version, about, long_about = None)]
#[command(propagate_version = true)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
    /// Increase verbosity (can be supplied multiple times).
    #[arg(short, long, global = true, default_value_t = 1)]
    pub verbosity: usize,
}

#[derive(Subcommand)]
pub enum Commands {
    /// Pack Rust installations to serve later.
    Pack(PackArgs),
    /// Print all available platforms installations to the stdout.
    PlatformsList,
    /// Unpack Rust installation before serving into root registry.
    Unpack(UnpackArgs),
    /// Serve offline crates registry.
    Serve(ServeArgs),
}

#[derive(Args)]
pub struct UnpackArgs {
    /// Path to the src compressed file (we support tar file).
    #[arg(short, long)]
    pub packed_file: PathBuf,
    /// Extract the compressed file here (Be carefull this will override some files).
    #[arg(short, long)]
    pub root_registry: PathBuf,
}

#[derive(Args)]
pub struct PackArgs {
    /// Path to the dst compressed file.
    #[arg(short, long)]
    pub(crate) pack_file: PathBuf,
    /// The rust versions for collecting all installation files seperated by comma.
    /// Valid versions could be "1.67.1", "1.54", and "nightly-2014-12-18".
    /// In emptry case, Crates-Registry will pack the latest versions of the stable release and the nightly release.
    #[arg(short, long, value_delimiter = ',')]
    pub(crate) rust_versions: Vec<String>,
    /// The platforms for collecting seperated by comma.
    /// You can run `crates-registry platfroms-list` to show all available platfroms.
    /// Valid platforms could be x86_64-unknown-linux-gnu or x86_64-pc-windows-msvc.
    #[arg(long, value_delimiter = ',')]
    pub(crate) platforms: Vec<String>,
    /// Number of downloads that can be ran in parallel.
    #[arg(short, long, default_value_t = 16)]
    pub(crate) threads: usize,
    /// Where to download rustup files from.
    #[arg(short, long, default_value = "https://static.rust-lang.org")]
    pub(crate) source: String,
    /// Number of download retries before giving up.
    #[arg(long, default_value_t = 5)]
    pub(crate) retries: usize,
}

#[derive(Args)]
pub struct ServeArgs {
    /// The root directory of the registry. if the path does not exists Crates-Registry will create it's
    #[arg(long)]
    pub root_registry: PathBuf,
    /// The address to serve on. By default we serve on 0.0.0.0:5000
    #[arg(short, long, value_parser = SocketAddr::from_str, default_value_t = SocketAddr::from(([0, 0, 0, 0], 5000)))]
    pub binding_addr: SocketAddr,
    /// The address of the server. By default the address is the local address: 127.0.0.1:5000
    #[arg(short, long, value_parser = SocketAddr::from_str, default_value_t = SocketAddr::from(([127, 0, 0, 1], 5000)))]
    pub server_addr: SocketAddr,
    /// Path to the file holding the shared bearer auth token.
    ///
    /// If the file does not exist, a new random token is generated and
    /// written there (so it survives restarts). Defaults to
    /// `<root_registry>/token.txt`. Can be overridden at runtime without a
    /// file via the `REGISTRY_TOKEN` environment variable.
    #[arg(long)]
    pub token_file: Option<PathBuf>,
    /// Path to a PEM-encoded TLS certificate to serve HTTPS instead of
    /// plain HTTP. Must be supplied together with `--tls-key`. When both
    /// are omitted, the server runs as plain HTTP (unchanged default).
    #[arg(long, requires = "tls_key")]
    pub tls_cert: Option<PathBuf>,
    /// Path to a PEM-encoded TLS private key, paired with `--tls-cert` to
    /// enable HTTPS.
    #[arg(long, requires = "tls_cert")]
    pub tls_key: Option<PathBuf>,
}

impl ServeArgs {
    /// Assemble the optional (cert, key) TLS pair for `serve()`.
    ///
    /// clap's `requires` attributes on `--tls-cert`/`--tls-key` already
    /// prevent only one of the two from being supplied, but this stays
    /// defensive (and is unit-testable) in case `ServeArgs` is ever built
    /// another way (e.g. tests, a library caller) that bypasses clap's
    /// argument parsing/validation.
    pub fn tls_config(&self) -> anyhow::Result<Option<(PathBuf, PathBuf)>> {
        match (&self.tls_cert, &self.tls_key) {
            (Some(cert), Some(key)) => Ok(Some((cert.clone(), key.clone()))),
            (None, None) => Ok(None),
            _ => Err(anyhow::anyhow!(
                "--tls-cert and --tls-key must both be supplied together to enable HTTPS"
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(tls_cert: Option<PathBuf>, tls_key: Option<PathBuf>) -> ServeArgs {
        ServeArgs {
            root_registry: PathBuf::from("/tmp/registry"),
            binding_addr: SocketAddr::from(([0, 0, 0, 0], 5000)),
            server_addr: SocketAddr::from(([127, 0, 0, 1], 5000)),
            token_file: None,
            tls_cert,
            tls_key,
        }
    }

    #[test]
    fn tls_config_none_when_both_absent() {
        assert!(args(None, None).tls_config().unwrap().is_none());
    }

    #[test]
    fn tls_config_some_when_both_present() {
        let cert = PathBuf::from("cert.pem");
        let key = PathBuf::from("key.pem");
        let config = args(Some(cert.clone()), Some(key.clone()))
            .tls_config()
            .unwrap();
        assert_eq!(config, Some((cert, key)));
    }

    #[test]
    fn tls_config_errors_when_only_cert_present() {
        assert!(args(Some(PathBuf::from("cert.pem")), None)
            .tls_config()
            .is_err());
    }

    #[test]
    fn tls_config_errors_when_only_key_present() {
        assert!(args(None, Some(PathBuf::from("key.pem")))
            .tls_config()
            .is_err());
    }
}
