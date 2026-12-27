//! Checks the Docker Hub overview (docs/docker-hub.md, #34), which the release
//! workflow copies to the Docker Hub page: size limits, links, and drift of its
//! commands, ports and flags from README.md, docker-compose.yml and the CLI.

use std::collections::BTreeSet;
use std::path::Path;

use clap::{CommandFactory as _, Parser as _};
use crates_registry::{Cli, Commands};

const OVERVIEW: &str = include_str!("../docs/docker-hub.md");
const README: &str = include_str!("../README.md");
const COMPOSE: &str = include_str!("../docker-compose.yml");
const DOCKERFILE: &str = include_str!("../Dockerfile");
const WORKFLOW: &str = include_str!("../.github/workflows/docker-publish.yml");

const REPO_URL: &str = "https://github.com/TalRoni/crates-registry";
const IMAGE: &str = " talroni/crates-registry:latest ";

/// Docker Hub's limits; the sync action silently truncates longer texts.
const MAX_OVERVIEW_BYTES: usize = 25_000;
const MAX_SHORT_DESCRIPTION_BYTES: usize = 100;

/// The value of the only `key: value` line in the release workflow.
fn workflow_value(key: &str) -> &'static str {
    let values: Vec<_> = WORKFLOW
        .lines()
        .filter_map(|l| l.trim().strip_prefix(key)?.strip_prefix(": "))
        .collect();
    assert_eq!(values.len(), 1, "expected one `{key}:` in the workflow");
    values[0]
}

/// The lines inside (`true`) or outside (`false`) of ``` code blocks.
fn lines(markdown: &str, in_code: bool) -> Vec<&str> {
    let mut code = false;
    let mut found = Vec::new();
    for line in markdown.lines() {
        if line.trim_start().starts_with("```") {
            code = !code;
        } else if code == in_code {
            found.push(line);
        }
    }
    assert!(!code, "unclosed code block");
    found
}

/// The overview's `docker run` command for a `crates-registry` subcommand.
fn docker_run(subcommand: &str) -> &'static str {
    let commands: Vec<_> = lines(OVERVIEW, true)
        .into_iter()
        .filter(|l| l.starts_with("docker run ") && l.contains(&format!("{IMAGE}{subcommand} ")))
        .collect();
    assert_eq!(commands.len(), 1, "expected one `{subcommand}` command");
    commands[0]
}

/// GitHub's anchors for the headings of a Markdown file.
fn anchors(markdown: &str) -> BTreeSet<String> {
    lines(markdown, false)
        .into_iter()
        .filter(|l| l.starts_with('#'))
        .map(|l| {
            l.trim_start_matches('#')
                .trim()
                .to_lowercase()
                .chars()
                .filter(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_'))
                .map(|c| if c == ' ' { '-' } else { c })
                .collect()
        })
        .collect()
}

/// Checks a link offline. Only links into this repository are allowed, and
/// they must be absolute, because Docker Hub doesn't resolve relative ones.
fn check_link(url: &str) -> Result<(), String> {
    let rest = url
        .strip_prefix(REPO_URL)
        .ok_or_else(|| format!("`{url}` does not start with {REPO_URL}"))?;
    let (path, anchor) = match rest.split_once('#') {
        Some((path, anchor)) => (path, Some(anchor)),
        None => (rest, None),
    };
    let file = match path {
        "" => "README.md",
        _ => path
            .strip_prefix("/blob/main/")
            .ok_or_else(|| format!("`{url}` is not a file on main"))?,
    };
    let content = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(file))
        .map_err(|err| format!("`{url}`: {file}: {err}"))?;
    match anchor {
        Some(anchor) if !anchors(&content).contains(anchor) => {
            Err(format!("`{url}`: no such heading in {file}"))
        }
        _ => Ok(()),
    }
}

#[test]
fn fits_docker_hub_limits() {
    assert_eq!(workflow_value("readme-filepath"), "docs/docker-hub.md");
    assert!(!OVERVIEW.trim().is_empty());
    assert!(
        OVERVIEW.len() <= MAX_OVERVIEW_BYTES,
        "docs/docker-hub.md has {} bytes, Docker Hub allows {MAX_OVERVIEW_BYTES}",
        OVERVIEW.len()
    );
    let short = workflow_value("short-description");
    assert!(
        (1..=MAX_SHORT_DESCRIPTION_BYTES).contains(&short.len()),
        "short-description has {} bytes, Docker Hub allows {MAX_SHORT_DESCRIPTION_BYTES}",
        short.len()
    );
}

#[test]
fn links_resolve() {
    let prose = lines(OVERVIEW, false).join("\n");
    let links: Vec<_> = prose
        .split("](")
        .skip(1)
        .map(|rest| rest.split(')').next().unwrap())
        .collect();
    assert!(links.len() >= 5, "only found the links {links:?}");
    // Reference-style, autolinked and bare URLs would escape the check.
    assert_eq!(
        prose.matches("://").count(),
        links.len(),
        "write every URL outside of code blocks as [text](url)"
    );
    let errors: Vec<_> = links.iter().filter_map(|l| check_link(l).err()).collect();
    assert!(errors.is_empty(), "{errors:#?}");
}

#[test]
fn detects_bad_links() {
    for url in [
        "README.md#serving",
        "#security",
        "https://example.org/",
        "https://github.com/TalRoni/crates-registry#no-such-heading",
        "https://github.com/TalRoni/crates-registry/blob/main/no-such-file.md",
        "https://github.com/TalRoni/crates-registry/wiki",
    ] {
        assert!(check_link(url).is_err(), "bad link was accepted: {url}");
    }
}

/// README.md and docker-compose.yml are checked against the CLI by
/// documented-commands.rs and run by the compose smoke test, so the overview
/// only has to match them.
#[test]
fn commands_match_readme_and_compose() {
    let serve = docker_run("serve");
    assert!(
        README.lines().any(|l| l.trim_start_matches("$ ") == serve),
        "not in README.md: {serve}"
    );
    for subcommand in ["pack", "unpack"] {
        let command = docker_run(subcommand);
        let args = command.split_once(IMAGE).unwrap().1;
        assert!(
            COMPOSE.contains(&format!("command: \"{args}\"")),
            "not in docker-compose.yml: {args}"
        );
    }
    let compose = lines(OVERVIEW, true)
        .into_iter()
        .find(|l| l.contains("docker compose "))
        .expect("no docker compose command");
    assert!(
        README
            .lines()
            .any(|l| l.trim_start_matches("$ ") == compose),
        "not in README.md: {compose}"
    );

    // Any other docker command would be unchecked.
    let docker_commands = lines(OVERVIEW, true)
        .into_iter()
        .filter(|l| l.contains("docker "))
        .count();
    assert_eq!(docker_commands, 4, "extend this test for new commands");
}

#[test]
fn ports_user_and_flags_match() {
    let Commands::Serve(serve) = Cli::try_parse_from([
        "crates-registry",
        "serve",
        "--root-registry",
        "/registry",
        "-s",
        "192.0.2.10:80",
    ])
    .unwrap_or_else(|err| panic!("{err}"))
    .command
    else {
        unreachable!()
    };
    let default_addr = format!(
        "Without `-b` the server listens on `{}`",
        serve.binding_addr
    );
    assert!(OVERVIEW.contains(&default_addr), "missing: {default_addr}");

    let arg = |name: &str| {
        DOCKERFILE
            .lines()
            .find_map(|l| l.strip_prefix(&format!("ARG {name}=")))
            .unwrap()
    };
    let user = format!("{}:{}", arg("REGISTRY_UID"), arg("REGISTRY_GID"));
    for text in ["unprivileged user ", "chown -R ", "belong to "] {
        assert!(
            OVERVIEW.contains(&format!("{text}{user}")),
            "missing: {text}{user}"
        );
    }

    // Every `--flag` mentioned in the text exists.
    let cli = Cli::command();
    let known: BTreeSet<_> = cli
        .get_subcommands()
        .flat_map(|c| c.get_arguments())
        .filter_map(|a| a.get_long())
        .collect();
    let prose = lines(OVERVIEW, false).join("\n");
    let flags: Vec<_> = prose
        .split('`')
        .skip(1)
        .step_by(2)
        .filter_map(|code| code.split_whitespace().next()?.strip_prefix("--"))
        .collect();
    assert!(!flags.is_empty(), "no flags found in the text");
    for flag in flags {
        assert!(known.contains(flag), "unknown flag in the text: --{flag}");
    }
}
