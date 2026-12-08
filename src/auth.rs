//! Shared bearer-token authentication for mutating registry endpoints.
//!
//! This implements a deliberately simple, single-shared-secret auth model
//! suitable for a registry that is only reachable behind a VPN or other
//! network-level access control (see the warning rendered on `GET /me`).
//! It is *not* a substitute for per-user accounts, token revocation, rate
//! limiting or TLS.

use std::fs::create_dir_all;
use std::fs::OpenOptions;
use std::io::ErrorKind;
use std::io::Write as _;
use std::path::Path;
use std::sync::Arc;

use anyhow::Context as _;
use anyhow::Result;

use rand::RngCore;

use tracing::info;
use tracing::warn;

use warp::reject::Reject;
use warp::Filter;
use warp::Rejection;

/// Environment variable that, if set to a non-empty value, takes
/// precedence over whatever is stored in the token file.
pub const TOKEN_ENV_VAR: &str = "REGISTRY_TOKEN";

/// The `Authorization` header scheme we require clients to use.
const BEARER_PREFIX: &str = "Bearer ";

/// Number of random bytes used to generate a new token (hex-encoded, so
/// the resulting token is twice this length).
const TOKEN_BYTES: usize = 32;

/// An error rejecting a request because of missing/invalid authentication.
#[derive(Debug)]
pub struct AuthError(pub String);

impl Reject for AuthError {}

/// Generate a new cryptographically random token, hex-encoded.
fn generate_token() -> String {
    let mut bytes = [0u8; TOKEN_BYTES];
    rand::thread_rng().fill_bytes(&mut bytes);
    bytes.iter().map(|b| format!("{:02x}", b)).collect()
}

/// Write `token` to `path` with restrictive (owner-only) permissions,
/// creating parent directories as necessary.
fn write_token_file(path: &Path, token: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            create_dir_all(parent)
                .with_context(|| format!("failed to create directory {}", parent.display()))?;
        }
    }

    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        // Create with 0600 right away so there is no window where the
        // file is world/group readable.
        options.mode(0o600);
    }

    let mut file = options
        .open(path)
        .with_context(|| format!("failed to create token file {}", path.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        // Belt-and-suspenders: also explicitly set the mode in case the
        // file already existed with different permissions (`create(true)`
        // does not change the mode of a pre-existing file).
        let mut perms = file
            .metadata()
            .with_context(|| format!("failed to stat token file {}", path.display()))?
            .permissions();
        perms.set_mode(0o600);
        file.set_permissions(perms)
            .with_context(|| format!("failed to chmod token file {}", path.display()))?;
    }

    file.write_all(token.as_bytes())
        .with_context(|| format!("failed to write token file {}", path.display()))?;
    Ok(())
}

/// Generate a fresh token and persist it to `path`.
fn regenerate(path: &Path) -> Result<String> {
    let token = generate_token();
    write_token_file(path, &token)?;
    info!(
        "generated a new registry token and wrote it to {} (value not logged)",
        path.display()
    );
    Ok(token)
}

/// Load the shared registry token, generating and persisting a new one if
/// necessary.
///
/// Precedence:
/// 1. The `REGISTRY_TOKEN` environment variable, if set to a non-empty
///    value, always wins and the file is left untouched.
/// 2. The token file at `path`:
///    - Missing file: generate a new token and create the file.
///    - Empty or unreadable (non-UTF-8) file: treat it as corrupt, warn
///      loudly, and regenerate (overwriting the file) rather than silently
///      continuing with no token or aborting the server start.
///    - Otherwise: reuse the stored token so it survives restarts.
pub fn load_or_generate_token(path: &Path) -> Result<String> {
    if let Ok(env_token) = std::env::var(TOKEN_ENV_VAR) {
        let env_token = env_token.trim().to_string();
        if !env_token.is_empty() {
            info!(
                "using registry token from the {} environment variable (overrides token file)",
                TOKEN_ENV_VAR
            );
            return Ok(env_token);
        }
        warn!(
            "{} is set but empty; falling back to the token file",
            TOKEN_ENV_VAR
        );
    }

    match std::fs::read_to_string(path) {
        Ok(contents) => {
            let token = contents.trim().to_string();
            if token.is_empty() {
                warn!(
                    "token file {} is empty; generating a new token",
                    path.display()
                );
                regenerate(path)
            } else {
                info!("loaded existing registry token from {}", path.display());
                Ok(token)
            }
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {
            info!(
                "no token file found at {}; generating a new one",
                path.display()
            );
            regenerate(path)
        }
        Err(err) if err.kind() == ErrorKind::InvalidData => {
            // Most likely non-UTF-8 garbage: the file is corrupt.
            warn!(
                "token file {} is corrupt ({}); generating a new token",
                path.display(),
                err
            );
            regenerate(path)
        }
        Err(err) => {
            Err(err).with_context(|| format!("failed to read token file {}", path.display()))
        }
    }
}

/// Constant-time comparison of two byte strings (to avoid leaking the
/// token via timing side-channels on length-equal inputs).
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// A warp filter that enforces a valid `Authorization: Bearer <token>`
/// header, rejecting the request with [`AuthError`] otherwise.
pub fn with_auth(token: Arc<String>) -> impl Filter<Extract = (), Error = Rejection> + Clone {
    warp::header::optional::<String>("authorization")
        .and_then(move |header: Option<String>| {
            let token = token.clone();
            async move {
                let header = header.ok_or_else(|| {
                    warp::reject::custom(AuthError("missing Authorization header".to_string()))
                })?;

                let provided = header.strip_prefix(BEARER_PREFIX).ok_or_else(|| {
                    warp::reject::custom(AuthError(
                        "Authorization header must use the 'Bearer <token>' scheme".to_string(),
                    ))
                })?;

                if constant_time_eq(provided.as_bytes(), token.as_bytes()) {
                    Ok(())
                } else {
                    Err(warp::reject::custom(AuthError(
                        "invalid or missing authentication token".to_string(),
                    )))
                }
            }
        })
        .untuple_one()
}

#[cfg(test)]
mod tests {
    use super::*;

    use tempfile::tempdir;

    // Serializes access to `REGISTRY_TOKEN` across tests in this module;
    // std::env::set_var/remove_var are process-global, so without this a
    // test asserting file-based behavior can race with
    // `env_var_overrides_file` mutating the environment concurrently.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn generates_and_persists_token() {
        let _guard = ENV_LOCK.lock().unwrap();
        std::env::remove_var(TOKEN_ENV_VAR);
        let dir = tempdir().unwrap();
        let path = dir.path().join("token.txt");

        let token1 = load_or_generate_token(&path).unwrap();
        assert!(!token1.is_empty());

        // Second call should reuse the same, now-persisted, token.
        let token2 = load_or_generate_token(&path).unwrap();
        assert_eq!(token1, token2);
    }

    #[test]
    fn regenerates_on_empty_file() {
        let _guard = ENV_LOCK.lock().unwrap();
        std::env::remove_var(TOKEN_ENV_VAR);
        let dir = tempdir().unwrap();
        let path = dir.path().join("token.txt");
        std::fs::write(&path, "").unwrap();

        let token = load_or_generate_token(&path).unwrap();
        assert!(!token.is_empty());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), token);
    }

    #[test]
    fn regenerates_on_corrupt_file() {
        let _guard = ENV_LOCK.lock().unwrap();
        std::env::remove_var(TOKEN_ENV_VAR);
        let dir = tempdir().unwrap();
        let path = dir.path().join("token.txt");
        // Invalid UTF-8.
        std::fs::write(&path, [0xff, 0xfe, 0xfd]).unwrap();

        let token = load_or_generate_token(&path).unwrap();
        assert!(!token.is_empty());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), token);
    }

    #[test]
    fn env_var_overrides_file() {
        let _guard = ENV_LOCK.lock().unwrap();
        let dir = tempdir().unwrap();
        let path = dir.path().join("token.txt");
        std::fs::write(&path, "from-file").unwrap();

        std::env::set_var(TOKEN_ENV_VAR, "from-env");
        let token = load_or_generate_token(&path).unwrap();
        std::env::remove_var(TOKEN_ENV_VAR);

        assert_eq!(token, "from-env");
        // File must be left untouched.
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "from-file");
    }

    #[test]
    fn constant_time_eq_works() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
    }
}
