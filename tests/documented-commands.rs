//! Guards the copy-paste commands in README.md, docker-compose.yml and the web
//! UI against drift from the real CLI (#59, #115).
//!
//! Every documented `crates-registry ...` invocation is extracted and run
//! through `Cli::try_parse_from`, so a renamed/removed flag or subcommand
//! fails CI. Docker examples that publish a port are additionally checked to
//! make the server actually listen on the published container port.

use clap::Parser as _;
use crates_registry::{Cli, Commands};

const README: &str = include_str!("../README.md");
const COMPOSE: &str = include_str!("../docker-compose.yml");
const PACK_PAGE: &str = include_str!("../frontend/src/components/LoadPackedFile.tsx");

/// Placeholders used in the docs, replaced by a concrete value that parses.
/// The compose interpolation of `CRATES_REGISTRY_SERVER_ADDR` comes first.
const PLACEHOLDERS: &[(&str, &str)] = &[
    (
        "${CRATES_REGISTRY_SERVER_ADDR:-CRATES_REGISTRY_SERVER_ADDR-not-set}",
        "192.0.2.10:80",
    ),
    ("<server ip>", "192.0.2.10"),
    ("<server-ip>", "192.0.2.10"),
];

/// A documented command line.
struct DocCommand {
    /// Where it came from, for error messages.
    origin: String,
    /// The `crates-registry` arguments (without the program name).
    args: Vec<String>,
    /// The container port published with `-p host:container` / `ports:`,
    /// if the command runs inside a container.
    published_container_port: Option<u16>,
}

fn substitute_placeholders(line: &str) -> String {
    PLACEHOLDERS
        .iter()
        .fold(line.to_string(), |acc, (from, to)| acc.replace(from, to))
}

fn split(line: &str) -> Vec<String> {
    substitute_placeholders(line)
        .split_whitespace()
        .map(str::to_string)
        .collect()
}

/// The container side of a `host:container` port mapping.
fn container_port(mapping: &str) -> u16 {
    let mapping = mapping.trim().trim_matches(|c| c == '"' || c == '\'');
    let container = mapping.rsplit(':').next().unwrap();
    // Strip an optional `/tcp` protocol suffix.
    let container = container.split('/').next().unwrap();
    container
        .parse()
        .unwrap_or_else(|_| panic!("bad port mapping `{mapping}`"))
}

/// Extract commands from the ```bash code blocks of the README.
fn readme_commands() -> Vec<DocCommand> {
    let mut commands = Vec::new();
    let mut in_bash = false;
    let mut pending: Option<(usize, String)> = None;

    for (idx, raw) in README.lines().enumerate() {
        let lineno = idx + 1;
        let trimmed = raw.trim();
        if let Some(info) = trimmed.strip_prefix("```") {
            in_bash = !in_bash && matches!(info, "bash" | "sh" | "shell" | "console");
            continue;
        }
        if !in_bash {
            continue;
        }

        // Join `\`-continued lines.
        let (start, mut line) = match pending.take() {
            Some((start, prefix)) => (start, format!("{prefix} {trimmed}")),
            None => (lineno, trimmed.to_string()),
        };
        if let Some(stripped) = line.strip_suffix('\\') {
            pending = Some((start, stripped.trim_end().to_string()));
            continue;
        }
        if let Some(stripped) = line.strip_prefix("$ ") {
            line = stripped.to_string();
        }

        let tokens = split(&line);
        let origin = format!("README.md:{start}: {line}");
        if tokens.first().map(String::as_str) == Some("crates-registry") {
            commands.push(DocCommand {
                origin,
                args: tokens[1..].to_vec(),
                published_container_port: None,
            });
        } else if tokens.first().map(String::as_str) == Some("docker") {
            // `crates-registry`, `crates-registry:tag`, `talroni/crates-registry:tag`, ...
            let is_image = |t: &str| {
                let name = t.rsplit('/').next().unwrap();
                name == "crates-registry" || name.starts_with("crates-registry:")
            };
            // Skip `--name crates-registry` (container name, not the image).
            let Some(image_pos) =
                (1..tokens.len()).find(|&i| is_image(&tokens[i]) && tokens[i - 1] != "--name")
            else {
                panic!("{origin}: docker command without a crates-registry image");
            };
            let docker_args = &tokens[..image_pos];
            let port = docker_args.iter().enumerate().find_map(|(i, t)| {
                if t == "-p" || t == "--publish" {
                    Some(container_port(&docker_args[i + 1]))
                } else {
                    t.strip_prefix("--publish=")
                        .or_else(|| t.strip_prefix("-p"))
                        .map(container_port)
                }
            });
            commands.push(DocCommand {
                origin,
                args: tokens[image_pos + 1..].to_vec(),
                published_container_port: port,
            });
        }
    }
    assert!(pending.is_none(), "README ends inside a continued line");
    commands
}

/// Extract `command:` lines (plus their `ports:`) from docker-compose.yml.
///
/// Deliberately a small line-based reader for the simple, flat compose file
/// in this repo, to avoid pulling in a YAML dependency.
fn compose_commands() -> Vec<DocCommand> {
    struct Service {
        name: String,
        command: Option<(usize, String)>,
        ports: Vec<u16>,
    }
    let mut services: Vec<Service> = Vec::new();
    let mut in_ports = false;

    for (idx, raw) in COMPOSE.lines().enumerate() {
        let indent = raw.len() - raw.trim_start().len();
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if indent == 2 && trimmed.ends_with(':') {
            services.push(Service {
                name: trimmed.trim_end_matches(':').to_string(),
                command: None,
                ports: Vec::new(),
            });
            in_ports = false;
            continue;
        }
        let Some(service) = services.last_mut() else {
            continue;
        };
        if indent == 4 {
            in_ports = trimmed == "ports:";
            if let Some(cmd) = trimmed.strip_prefix("command:") {
                let cmd = cmd.trim().trim_matches(|c| c == '"' || c == '\'');
                service.command = Some((idx + 1, cmd.to_string()));
            }
        } else if in_ports {
            if let Some(mapping) = trimmed.strip_prefix("- ") {
                service.ports.push(container_port(mapping));
            }
        }
    }

    services
        .into_iter()
        .filter_map(|s| {
            let (lineno, cmd) = s.command?;
            assert!(
                s.ports.len() <= 1,
                "service `{}` publishes several ports; extend this test",
                s.name
            );
            Some(DocCommand {
                origin: format!("docker-compose.yml:{lineno} ({}): {cmd}", s.name),
                args: split(&cmd),
                published_container_port: s.ports.first().copied(),
            })
        })
        .collect()
}

/// Extract the commands from the `<Highlight>` blocks of the web UI's pack
/// page. JSX joins the lines of such a block with spaces.
fn pack_page_commands() -> Vec<DocCommand> {
    PACK_PAGE
        .split("<Highlight")
        .skip(1)
        .map(|block| {
            let (text, _) = block
                .split_once('>')
                .and_then(|(_, text)| text.split_once("</Highlight>"))
                .expect("LoadPackedFile.tsx: <Highlight> without a closing tag");
            let tokens = split(text);
            assert_eq!(
                tokens.first().map(String::as_str),
                Some("crates-registry"),
                "LoadPackedFile.tsx: expected a plain-text command in <Highlight>, got `{text}`"
            );
            DocCommand {
                origin: format!("LoadPackedFile.tsx: {}", tokens.join(" ")),
                args: tokens[1..].to_vec(),
                published_container_port: None,
            }
        })
        .collect()
}

/// Rust versions accepted by `pack --rust-versions`.
///
/// Mirrors the channel forms understood by `src/rustup.rs` (`stable`,
/// `beta`, `nightly`, `nightly-YYYY-MM-DD`, `X.Y[.Z]`). `PackArgs` fields are
/// crate-private, so the documented argv is inspected directly instead.
fn is_valid_rust_version(version: &str) -> bool {
    let is_date = |d: &str| {
        let parts: Vec<_> = d.split('-').collect();
        parts.len() == 3
            && [4, 2, 2]
                .iter()
                .zip(&parts)
                .all(|(len, p)| p.len() == *len && p.bytes().all(|b| b.is_ascii_digit()))
    };
    let is_semver = |v: &str| {
        let parts: Vec<_> = v.split('.').collect();
        (2..=3).contains(&parts.len())
            && parts
                .iter()
                .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
    };
    matches!(version, "stable" | "beta" | "nightly")
        || version.strip_prefix("nightly-").is_some_and(is_date)
        || is_semver(version)
}

fn check(command: &DocCommand) {
    let argv = std::iter::once("crates-registry".to_string()).chain(command.args.iter().cloned());
    let cli = match Cli::try_parse_from(argv) {
        Ok(cli) => cli,
        Err(err) => panic!(
            "documented command does not parse:\n  {}\n{err}",
            command.origin
        ),
    };

    if matches!(cli.command, Commands::Pack(_)) {
        let versions = command.args.iter().enumerate().find_map(|(i, a)| {
            if a == "--rust-versions" || a == "-r" {
                command.args.get(i + 1).map(String::as_str)
            } else {
                a.strip_prefix("--rust-versions=")
                    .or_else(|| a.strip_prefix("-r=").or_else(|| a.strip_prefix("-r")))
            }
        });
        if let Some(versions) = versions {
            for version in versions.split(',') {
                assert!(
                    is_valid_rust_version(version),
                    "invalid rust version `{version}` in:\n  {}",
                    command.origin
                );
            }
        }
    }

    if let Commands::Serve(serve) = &cli.command {
        if let Some(port) = command.published_container_port {
            assert_eq!(
                serve.binding_addr.port(),
                port,
                "serve binds port {} but the container publishes port {port} (pass `-b 0.0.0.0:{port}`):\n  {}",
                serve.binding_addr.port(),
                command.origin
            );
            assert!(
                serve.binding_addr.ip().is_unspecified(),
                "serve inside a container must bind 0.0.0.0, not {}:\n  {}",
                serve.binding_addr.ip(),
                command.origin
            );
        }
    }
}

#[test]
fn readme_commands_parse() {
    let commands = readme_commands();
    // Guard the extractor itself: pack, unpack, 2x docker serve, TLS and
    // public-url serve examples.
    assert!(
        commands.len() >= 6,
        "only found {} commands in README.md; did the extractor break?",
        commands.len()
    );
    for sub in ["pack", "unpack", "serve"] {
        assert!(
            commands
                .iter()
                .any(|c| c.args.first().map(String::as_str) == Some(sub)),
            "no `{sub}` example found in README.md"
        );
    }
    assert!(
        commands
            .iter()
            .any(|c| c.published_container_port.is_some()),
        "no docker serve example found in README.md"
    );
    commands.iter().for_each(check);
}

#[test]
fn compose_commands_parse() {
    let commands = compose_commands();
    let subcommands: Vec<_> = commands
        .iter()
        .filter_map(|c| c.args.first().map(String::as_str))
        .collect();
    assert_eq!(subcommands, ["pack", "unpack", "serve"]);
    assert!(
        commands
            .iter()
            .any(|c| c.args[0] == "serve" && c.published_container_port.is_some()),
        "compose serve service publishes no port"
    );
    commands.iter().for_each(check);
}

#[test]
fn pack_page_commands_parse() {
    let commands = pack_page_commands();
    assert_eq!(commands.len(), 1);
    assert_eq!(commands[0].args[0], "pack");
    commands.iter().for_each(check);
}

/// The checks above must actually catch the drift reported in #59.
#[test]
fn detects_known_bad_commands() {
    let bad = [
        ("pack --packed-file /p.tar --root-registry /r", None),
        (
            "pack --rust-version 1.68.0 --platform x86_64-unknown-linux-gnu --pack-file /p.tar",
            None,
        ),
        (
            "pack --pack-file /p.tar --rust-versions 1.67.1,04-03-2023-nightly",
            None,
        ),
        (
            "serve --root-registry /registry -s <server-ip>:80",
            Some(80),
        ),
        ("serve --root-registry /registry -s <server ip>", None),
        // As shown by the web UI before #115.
        (
            "pack --pack_file /p.tar --rust-versions nightly-2022-12-20",
            None,
        ),
        (
            "pack --pack-file /p.tar --rust-versions nightly-20-12-2022",
            None,
        ),
        (
            "pack --pack-file /p.tar --rust-versions=1.67.1,04-03-2023-nightly",
            None,
        ),
    ];
    for (line, port) in bad {
        let command = DocCommand {
            origin: line.to_string(),
            args: split(line),
            published_container_port: port,
        };
        assert!(
            std::panic::catch_unwind(|| check(&command)).is_err(),
            "known-bad command was accepted: {line}"
        );
    }
}
