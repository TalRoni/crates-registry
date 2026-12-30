use std::{net::SocketAddr, path::PathBuf, str::FromStr, time::Duration};

use clap::{Args, Parser, Subcommand};

use crate::git_backend::GitBackendLimits;
use crate::pack::{UnpackLimits, UnpackOptions};
use crate::public_url::PublicUrl;
use crate::serve::ConnectionLimits;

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

/// The options for unpacking a pack file, shared by `unpack` and `serve`.
#[derive(Args)]
pub struct UnpackLimitArgs {
    /// Maximum total size, in bytes, a pack file may unpack to. Larger packs
    /// are rejected as a whole. The default is 2 GiB; raise it for packs with
    /// several toolchains for several platforms.
    #[arg(long, value_name = "BYTES", env = "REGISTRY_MAX_UNPACKED_SIZE", default_value_t = UnpackLimits::DEFAULT_MAX_TOTAL_BYTES, value_parser = clap::value_parser!(u64).range(1..))]
    pub max_unpacked_size: u64,
    /// Maximum size, in bytes, a single file in a pack may unpack to. The
    /// default is 512 MiB.
    #[arg(long, value_name = "BYTES", env = "REGISTRY_MAX_UNPACKED_ENTRY_SIZE", default_value_t = UnpackLimits::DEFAULT_MAX_ENTRY_BYTES, value_parser = clap::value_parser!(u64).range(1..))]
    pub max_unpacked_entry_size: u64,
    /// Accept pack files without a `pack-manifest.json`, as made by releases
    /// before it was added. Such a pack may be incomplete without an error,
    /// so check that the file was copied completely.
    #[arg(long)]
    pub allow_missing_manifest: bool,
}

impl UnpackLimitArgs {
    /// The limits on what a pack file may expand to (#82).
    pub fn limits(&self) -> UnpackLimits {
        UnpackLimits {
            max_total_bytes: self.max_unpacked_size,
            max_entry_bytes: self.max_unpacked_entry_size,
        }
    }

    /// All options for unpacking a pack file.
    pub fn options(&self) -> UnpackOptions {
        UnpackOptions {
            limits: self.limits(),
            allow_missing_manifest: self.allow_missing_manifest,
        }
    }
}

#[derive(Args)]
pub struct UnpackArgs {
    /// Path to the src compressed file (we support tar file).
    #[arg(short, long)]
    pub packed_file: PathBuf,
    /// Extract the compressed file here (Be carefull this will override some files).
    #[arg(short, long)]
    pub root_registry: PathBuf,
    #[command(flatten)]
    pub unpack_limits: UnpackLimitArgs,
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
    /// A `Cargo.lock` whose crates.io dependencies (`.crate` files and index
    /// entries) are added to the pack. Can be given multiple times. Git and
    /// path dependencies are skipped with a warning.
    #[arg(long = "crates-lockfile", value_name = "CARGO_LOCK")]
    pub(crate) crates_lockfiles: Vec<PathBuf>,
    /// Extra crates.io crates to add to the pack, as NAME@VERSION separated by comma
    /// (e.g. `serde@1.0.190,libc@0.2.150`).
    #[arg(long, value_delimiter = ',', value_name = "NAME@VERSION")]
    pub(crate) crates: Vec<String>,
    /// Sparse index to read the packed crates' index entries from.
    #[arg(long, default_value = "https://index.crates.io")]
    pub(crate) crates_index: String,
    /// Where to download `.crate` files from
    /// (`<crates-download>/<name>/<name>-<version>.crate`).
    #[arg(long, default_value = "https://static.crates.io/crates")]
    pub(crate) crates_download: String,
    /// Pack only crates (from `--crates-lockfile` / `--crates`), no Rust toolchains.
    #[arg(long, conflicts_with_all = ["rust_versions", "platforms"])]
    pub(crate) no_toolchains: bool,
}

/// Upper bound for `--http2-idle-timeout` (a year), so that adding it to the
/// current time can't overflow.
const MAX_IDLE_TIMEOUT_SECS: u64 = 365 * 24 * 60 * 60;

#[derive(Args)]
pub struct ServeArgs {
    /// The root directory of the registry. if the path does not exists Crates-Registry will create it's
    #[arg(long)]
    pub root_registry: PathBuf,
    /// The address to serve on. By default we serve on 0.0.0.0:5000
    #[arg(short, long, value_parser = SocketAddr::from_str, default_value_t = SocketAddr::from(([0, 0, 0, 0], 5000)))]
    pub binding_addr: SocketAddr,
    /// The address of the server. By default the address is the local address: 127.0.0.1:5000.
    /// Used to derive the advertised URL when `--public-url` is not given.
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
    /// The public base URL (scheme://host[:port]) that clients use to reach
    /// this registry, e.g. `https://crates.example.org`. It is advertised in
    /// the index' `config.json` (`dl`/`api`) and the `/me` cargo snippet.
    /// Use it when serving behind a DNS name or a reverse proxy. Defaults to
    /// `https://<server-addr>` when TLS is enabled and `http://<server-addr>`
    /// otherwise.
    #[arg(long, value_parser = PublicUrl::from_str)]
    pub public_url: Option<PublicUrl>,
    /// Maximum number of concurrent `git http-backend` processes serving
    /// the git index (`/git/index`). Requests beyond it get
    /// `503 Service Unavailable` with `Retry-After`.
    #[arg(long, default_value_t = GitBackendLimits::DEFAULT_MAX_CONCURRENT, value_parser = clap::builder::RangedU64ValueParser::<usize>::new().range(1..))]
    pub git_max_concurrent: usize,
    /// Maximum number of concurrent `git http-backend` processes for one
    /// client address (IPv6: per /64). Requests beyond it get
    /// `503 Service Unavailable` with `Retry-After`. 0 disables this limit,
    /// e.g. behind a reverse proxy, where all clients share one address.
    /// [default: half of `--git-max-concurrent`, rounded up]
    #[arg(long, value_name = "N")]
    pub git_max_concurrent_per_ip: Option<usize>,
    /// Maximum request body size, in bytes, for the git index
    /// (`/git/index`). Larger requests get `413 Payload Too Large`.
    #[arg(long, default_value_t = GitBackendLimits::DEFAULT_MAX_BODY_BYTES)]
    pub git_max_body_size: u64,
    /// Time limit, in seconds, for a whole git index (`/git/index`) request,
    /// including streaming the response; the request is aborted and its
    /// `git http-backend` process killed when it is exceeded.
    #[arg(long, default_value_t = GitBackendLimits::DEFAULT_TIMEOUT.as_secs(), value_parser = clap::value_parser!(u64).range(1..))]
    pub git_timeout: u64,
    /// On SIGTERM/SIGINT, how many seconds to let in-flight requests (e.g.
    /// a publish or pack-file upload) finish before exiting. New
    /// connections are refused as soon as the signal arrives. Keep this
    /// below your container stop timeout (`docker stop -t`, compose
    /// `stop_grace_period`, Kubernetes `terminationGracePeriodSeconds`).
    #[arg(long, value_name = "SECS", default_value_t = 30)]
    pub shutdown_timeout: u64,
    /// Maximum number of concurrently open client connections (HTTP/1.1,
    /// HTTP/2 and TLS alike). Connections beyond it are closed right away;
    /// they are accepted again once open connections close.
    #[arg(long, env = "REGISTRY_MAX_CONNECTIONS", default_value_t = ConnectionLimits::DEFAULT_MAX_CONNECTIONS, value_parser = clap::builder::RangedU64ValueParser::<usize>::new().range(1..))]
    pub max_connections: usize,
    /// Maximum number of concurrently open connections from one client
    /// address (IPv6: per /64). Connections beyond it are closed right away.
    /// 0 disables this limit, e.g. behind a reverse proxy, where all clients
    /// share one address.
    /// [default: half of `--max-connections`, rounded up]
    #[arg(long, value_name = "N", env = "REGISTRY_MAX_CONNECTIONS_PER_IP")]
    pub max_connections_per_ip: Option<usize>,
    /// How many seconds an HTTP/2 connection may stay open without a request
    /// in progress before the server closes it (with GOAWAY). At least 30.
    #[arg(long, value_name = "SECS", env = "REGISTRY_HTTP2_IDLE_TIMEOUT", default_value_t = ConnectionLimits::DEFAULT_HTTP2_IDLE_TIMEOUT.as_secs(), value_parser = clap::value_parser!(u64).range(30..=MAX_IDLE_TIMEOUT_SECS))]
    pub http2_idle_timeout: u64,
    #[command(flatten)]
    pub unpack_limits: UnpackLimitArgs,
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

    /// The resource limits for serving the git index.
    pub fn git_limits(&self) -> GitBackendLimits {
        GitBackendLimits {
            max_concurrent: self.git_max_concurrent,
            max_concurrent_per_ip: self
                .git_max_concurrent_per_ip
                .unwrap_or(self.git_max_concurrent.div_ceil(2)),
            max_body_bytes: self.git_max_body_size,
            timeout: Duration::from_secs(self.git_timeout),
        }
    }

    /// The client connection limits (#79, #124).
    pub fn connection_limits(&self) -> ConnectionLimits {
        ConnectionLimits {
            max_connections: self.max_connections,
            max_connections_per_ip: self
                .max_connections_per_ip
                .unwrap_or(self.max_connections.div_ceil(2)),
            http2_idle_timeout: Duration::from_secs(self.http2_idle_timeout),
            ..ConnectionLimits::default()
        }
    }

    /// The effective public URL advertised to clients: `--public-url` if
    /// given, otherwise derived from `--server-addr` with `https` when TLS
    /// is enabled (`--tls-cert`/`--tls-key`) and `http` otherwise.
    pub fn effective_public_url(&self) -> PublicUrl {
        match &self.public_url {
            Some(url) => url.clone(),
            None => PublicUrl::from_socket_addr(
                &self.server_addr,
                self.tls_cert.is_some() && self.tls_key.is_some(),
            ),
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
            public_url: None,
            git_max_concurrent: GitBackendLimits::DEFAULT_MAX_CONCURRENT,
            git_max_concurrent_per_ip: None,
            git_max_body_size: GitBackendLimits::DEFAULT_MAX_BODY_BYTES,
            git_timeout: GitBackendLimits::DEFAULT_TIMEOUT.as_secs(),
            shutdown_timeout: 30,
            max_connections: ConnectionLimits::DEFAULT_MAX_CONNECTIONS,
            max_connections_per_ip: None,
            http2_idle_timeout: ConnectionLimits::DEFAULT_HTTP2_IDLE_TIMEOUT.as_secs(),
            unpack_limits: UnpackLimitArgs {
                max_unpacked_size: UnpackLimits::DEFAULT_MAX_TOTAL_BYTES,
                max_unpacked_entry_size: UnpackLimits::DEFAULT_MAX_ENTRY_BYTES,
                allow_missing_manifest: false,
            },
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

    #[test]
    fn public_url_defaults_to_http_server_addr() {
        assert_eq!(
            args(None, None).effective_public_url().as_str(),
            "http://127.0.0.1:5000"
        );
    }

    #[test]
    fn public_url_defaults_to_https_with_tls() {
        let a = args(
            Some(PathBuf::from("cert.pem")),
            Some(PathBuf::from("key.pem")),
        );
        assert_eq!(a.effective_public_url().as_str(), "https://127.0.0.1:5000");
    }

    #[test]
    fn explicit_public_url_wins() {
        let mut a = args(
            Some(PathBuf::from("cert.pem")),
            Some(PathBuf::from("key.pem")),
        );
        a.public_url = Some("https://crates.example.org".parse().unwrap());
        assert_eq!(
            a.effective_public_url().as_str(),
            "https://crates.example.org"
        );
    }

    #[test]
    fn cli_parses_public_url_flag() {
        let cli = Cli::try_parse_from([
            "crates-registry",
            "serve",
            "--root-registry",
            "/tmp/r",
            "--public-url",
            "https://crates.example.org/",
        ])
        .unwrap();
        let Commands::Serve(a) = cli.command else {
            panic!("expected serve")
        };
        assert_eq!(
            a.effective_public_url().as_str(),
            "https://crates.example.org"
        );
    }

    #[test]
    fn cli_parses_crate_pack_flags() {
        let cli = Cli::try_parse_from([
            "crates-registry",
            "pack",
            "--pack-file",
            "p.tar",
            "--no-toolchains",
            "--crates-lockfile",
            "a/Cargo.lock",
            "--crates-lockfile",
            "b/Cargo.lock",
            "--crates",
            "serde@1.0.190,libc@0.2.150",
        ])
        .unwrap();
        let Commands::Pack(a) = cli.command else {
            panic!("expected pack")
        };
        assert!(a.no_toolchains);
        assert_eq!(
            a.crates_lockfiles,
            [PathBuf::from("a/Cargo.lock"), PathBuf::from("b/Cargo.lock")]
        );
        assert_eq!(a.crates, ["serde@1.0.190", "libc@0.2.150"]);
        assert_eq!(a.crates_index, "https://index.crates.io");
        assert_eq!(a.crates_download, "https://static.crates.io/crates");

        // Toolchain-only invocations are unchanged.
        let cli = Cli::try_parse_from([
            "crates-registry",
            "pack",
            "--pack-file",
            "p.tar",
            "--rust-versions",
            "1.70.0",
        ])
        .unwrap();
        let Commands::Pack(a) = cli.command else {
            panic!("expected pack")
        };
        assert!(!a.no_toolchains && a.crates.is_empty() && a.crates_lockfiles.is_empty());

        assert!(Cli::try_parse_from([
            "crates-registry",
            "pack",
            "--pack-file",
            "p.tar",
            "--no-toolchains",
            "--rust-versions",
            "1.70.0",
        ])
        .is_err());
    }

    #[test]
    fn cli_rejects_invalid_public_url() {
        assert!(Cli::try_parse_from([
            "crates-registry",
            "serve",
            "--root-registry",
            "/tmp/r",
            "--public-url",
            "https://crates.example.org/some/path",
        ])
        .is_err());
    }

    #[test]
    fn cli_git_backend_limits() {
        let serve = |extra: &[&str]| {
            let mut args = vec!["crates-registry", "serve", "--root-registry", "/tmp/r"];
            args.extend_from_slice(extra);
            Cli::try_parse_from(args).map(|cli| match cli.command {
                Commands::Serve(a) => a.git_limits(),
                _ => panic!("expected serve"),
            })
        };

        assert_eq!(serve(&[]).unwrap(), GitBackendLimits::default());
        assert_eq!(
            serve(&[
                "--git-max-concurrent",
                "4",
                "--git-max-body-size",
                "65536",
                "--git-timeout",
                "30",
            ])
            .unwrap(),
            GitBackendLimits {
                max_concurrent: 4,
                max_concurrent_per_ip: 2,
                max_body_bytes: 65536,
                timeout: Duration::from_secs(30),
            }
        );
        let per_ip = |extra: &[&str]| serve(extra).unwrap().max_concurrent_per_ip;
        assert_eq!(per_ip(&["--git-max-concurrent", "1"]), 1);
        assert_eq!(per_ip(&["--git-max-concurrent-per-ip", "3"]), 3);
        assert_eq!(per_ip(&["--git-max-concurrent-per-ip", "0"]), 0);
        assert!(serve(&["--git-max-concurrent", "0"]).is_err());
        assert!(serve(&["--git-timeout", "0"]).is_err());
    }

    #[test]
    fn cli_unpack_limits() {
        let serve = ["crates-registry", "serve", "--root-registry", "/tmp/r"];
        let unpack = [
            "crates-registry",
            "unpack",
            "--packed-file",
            "p.tar",
            "--root-registry",
            "/tmp/r",
        ];
        for command in [&serve[..], &unpack[..]] {
            let parse = |extra: &[&str]| {
                Cli::try_parse_from(command.iter().chain(extra)).map(|cli| match cli.command {
                    Commands::Serve(a) => a.unpack_limits.options(),
                    Commands::Unpack(a) => a.unpack_limits.options(),
                    _ => panic!("expected serve or unpack"),
                })
            };

            // Only meaningful if the env vars aren't set in the test
            // environment.
            if std::env::var_os("REGISTRY_MAX_UNPACKED_SIZE").is_none()
                && std::env::var_os("REGISTRY_MAX_UNPACKED_ENTRY_SIZE").is_none()
            {
                assert_eq!(parse(&[]).unwrap(), UnpackOptions::default());
            }
            assert_eq!(
                parse(&[
                    "--max-unpacked-size",
                    "4096",
                    "--max-unpacked-entry-size",
                    "1024",
                ])
                .unwrap()
                .limits,
                UnpackLimits {
                    max_total_bytes: 4096,
                    max_entry_bytes: 1024,
                }
            );
            assert!(!parse(&[]).unwrap().allow_missing_manifest);
            assert!(
                parse(&["--allow-missing-manifest"])
                    .unwrap()
                    .allow_missing_manifest
            );
            assert!(parse(&["--max-unpacked-size", "0"]).is_err());
            assert!(parse(&["--max-unpacked-entry-size", "0"]).is_err());
        }
    }

    #[test]
    fn cli_max_connections() {
        let serve = |extra: &[&str]| {
            let mut args = vec!["crates-registry", "serve", "--root-registry", "/tmp/r"];
            args.extend_from_slice(extra);
            Cli::try_parse_from(args).map(|cli| match cli.command {
                Commands::Serve(a) => a.connection_limits(),
                _ => panic!("expected serve"),
            })
        };

        // Only meaningful if the env vars aren't set in the test environment.
        if [
            "REGISTRY_MAX_CONNECTIONS",
            "REGISTRY_MAX_CONNECTIONS_PER_IP",
            "REGISTRY_HTTP2_IDLE_TIMEOUT",
        ]
        .iter()
        .all(|var| std::env::var_os(var).is_none())
        {
            assert_eq!(serve(&[]).unwrap(), ConnectionLimits::default());
            // The cap per address follows the total.
            assert_eq!(
                serve(&["--max-connections", "9"]).unwrap(),
                ConnectionLimits {
                    max_connections: 9,
                    max_connections_per_ip: 5,
                    ..ConnectionLimits::default()
                }
            );
        }
        assert_eq!(
            serve(&[
                "--max-connections",
                "8",
                "--max-connections-per-ip",
                "0",
                "--http2-idle-timeout",
                "30",
            ])
            .unwrap(),
            ConnectionLimits {
                max_connections: 8,
                max_connections_per_ip: 0,
                http2_idle_timeout: Duration::from_secs(30),
                ..ConnectionLimits::default()
            }
        );
        assert!(serve(&["--http2-idle-timeout", "29"]).is_err());
        assert!(serve(&["--max-connections", "0"]).is_err());
    }
}
