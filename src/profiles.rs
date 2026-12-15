//! Backend profiles: named, persisted backend configurations in `~/.telex/config.toml`.
//!
//! A "backend" is a named profile (a key) describing one configured store: its kind
//! (sqlite/postgres), its connection, and — for postgres — how to authenticate. At
//! runtime a backend is selected by name (`--backend <key>` / `$TELEX_BACKEND` / the
//! `default` pointer), falling back to an implicit `default` SQLite store so a fresh
//! machine works with zero setup.

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use crate::backend::Backend;

#[cfg(feature = "postgres")]
mod password_command;

/// Drain only credential invocations owned by this process before orderly host exit.
///
/// Logical operation deadlines are unchanged. Cleanup uses one three-second
/// observation budget; missing receipt visibly holds the host rather than
/// discarding ownership and reporting clean exit.
pub fn drain_password_commands_before_exit() {
    #[cfg(feature = "postgres")]
    password_command::drain_before_exit();
}

#[cfg(feature = "postgres")]
#[doc(hidden)]
pub use password_command::Obligation as CredentialCommandObligation;

#[cfg(feature = "postgres")]
#[doc(hidden)]
pub fn credential_command_obligations() -> Vec<CredentialCommandObligation> {
    password_command::pending()
}

#[cfg(feature = "postgres")]
#[doc(hidden)]
pub use password_command::DrainObservation as CredentialCommandDrain;

/// Diagnostic read of owner drain progress. Unlike
/// [`credential_command_obligations`], it never joins, reaps or publishes.
#[cfg(feature = "postgres")]
#[doc(hidden)]
pub fn credential_command_drain_observations() -> Vec<CredentialCommandDrain> {
    password_command::drain_observations()
}

/// The on-disk `config.toml`.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct ConfigFile {
    /// Name of the backend used when none is selected.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    #[serde(default)]
    pub backends: BTreeMap<String, BackendProfile>,
}

/// One named backend configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackendProfile {
    /// "sqlite" | "postgres".
    pub kind: String,

    // --- sqlite ---
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,

    // --- postgres ---
    /// Connection string: a libpq URI or a key=value DSN.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Absolute path to a private CA certificate trusted only by this profile.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tls_ca_file: Option<PathBuf>,
    /// "password" | "entra" (entra requires the `entra` feature).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth: Option<String>,
    /// Read the password from this environment variable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub password_env: Option<String>,
    /// Obtain the password by running this shell command (stdout, trimmed).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub password_command: Option<String>,
    /// Optional schema to isolate telex tables in.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    /// Entra credential mode: "auto" (dev/CLI login), "cli", or "managed".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entra_cred: Option<String>,
    /// Override the Entra token scope (defaults to the Azure PG Flexible Server scope).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entra_scope: Option<String>,
}

impl BackendProfile {
    /// A short human description of where this backend points.
    pub fn target(&self) -> String {
        match self.kind.as_str() {
            "sqlite" => self.path.clone().unwrap_or_else(default_sqlite_path),
            "postgres" => self
                .url
                .as_deref()
                .map(redact_conn)
                .unwrap_or_else(|| "(no connection string)".into()),
            _ => "(unknown)".into(),
        }
    }
}

/// A stable key identifying the *effective* physical store this profile resolves to — including the
/// inputs that change which store is actually opened: the sqlite `--db` override + `~` expansion
/// (mirroring `build`), and the postgres `schema` (the telex-table isolation boundary). The holder
/// registry is scoped by this key so a station on one store is never inferred as the `from` for a
/// send on another (DECISIONS 0010). Unlike `target()` (a display string) it must distinguish
/// same-server/different-schema and same-profile/different-`--db` stores.
pub fn store_key(profile: &BackendProfile, db_override: Option<&str>) -> String {
    match profile.kind.as_str() {
        "sqlite" => {
            let path = db_override
                .map(str::to_string)
                .or_else(|| profile.path.clone())
                .map(|p| expand_tilde(&p))
                .unwrap_or_else(default_sqlite_path);
            // Absolutize a relative path against the CWD so the *same* relative string
            // (e.g. `telex.db`) used from different working directories doesn't collide on one
            // store key — store_key exists precisely to keep distinct physical stores apart.
            // (Default and `~`-expanded paths are already absolute.)
            let path = {
                let p = std::path::Path::new(&path);
                if p.is_absolute() {
                    path
                } else {
                    std::env::current_dir()
                        .map(|cwd| cwd.join(p).to_string_lossy().into_owned())
                        .unwrap_or(path)
                }
            };
            format!("sqlite:{path}")
        }
        "postgres" => {
            let mut key = format!(
                "postgres:{}|{}",
                profile.url.as_deref().map(redact_conn).unwrap_or_default(),
                profile.schema.as_deref().unwrap_or("")
            );
            // A daemon connection opened under another trust policy cannot serve this profile.
            if let Some(path) = &profile.tls_ca_file {
                key.push_str("|tls-ca=");
                key.push_str(&path.to_string_lossy());
            }
            key
        }
        other => format!("{other}:{}", profile.target()),
    }
}

pub fn config_path() -> Result<PathBuf> {
    if let Ok(p) = std::env::var("TELEX_CONFIG") {
        return Ok(PathBuf::from(p));
    }
    Ok(crate::config::telex_home()?.join("config.toml"))
}

pub fn load() -> Result<ConfigFile> {
    let path = config_path()?;
    if !path.exists() {
        return Ok(ConfigFile::default());
    }
    let text =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))
}

pub fn save(cfg: &ConfigFile) -> Result<()> {
    crate::config::ensure_home()?;
    let path = config_path()?;
    let text = toml::to_string_pretty(cfg)?;
    std::fs::write(&path, text).with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

/// Resolve which backend to use: explicit selector, else `$TELEX_BACKEND`, else the
/// config `default` pointer, else an implicit `default` SQLite store.
pub fn resolve(
    selector: Option<&str>,
    db_override: Option<&str>,
) -> Result<(String, BackendProfile)> {
    let cfg = load()?;
    let name = selector
        .map(str::to_string)
        .or_else(|| std::env::var("TELEX_BACKEND").ok())
        .or_else(|| cfg.default.clone());

    match name {
        Some(n) => {
            let p = cfg.backends.get(&n).cloned().ok_or_else(|| {
                anyhow!(
                    "no backend named '{n}'. Add it with `telex backend add {n} ...`, \
                     or run `telex backend list`."
                )
            })?;
            Ok((n, p))
        }
        None => Ok(("default".to_string(), implicit_sqlite(db_override))),
    }
}

/// The built-in zero-config SQLite backend used when nothing is configured.
pub fn implicit_sqlite(db_override: Option<&str>) -> BackendProfile {
    BackendProfile {
        kind: "sqlite".into(),
        path: db_override.map(str::to_string),
        url: None,
        auth: None,
        password_env: None,
        password_command: None,
        schema: None,
        entra_cred: None,
        tls_ca_file: None,
        entra_scope: None,
    }
}

/// Build a live backend from a profile (initializing its schema).
pub async fn build(
    profile: &BackendProfile,
    db_override: Option<&str>,
) -> Result<Arc<dyn Backend>> {
    build_with_setup(profile, db_override, false).await
}

/// Build a live backend for an explicit `telex init`: re-apply schema setup even on a store
/// that records it as current, so the owner can repair objects that drifted.
pub async fn build_repairing_schema(
    profile: &BackendProfile,
    db_override: Option<&str>,
) -> Result<Arc<dyn Backend>> {
    build_with_setup(profile, db_override, true).await
}

#[allow(unused_variables)]
async fn build_with_setup(
    profile: &BackendProfile,
    db_override: Option<&str>,
    repair: bool,
) -> Result<Arc<dyn Backend>> {
    let backend: Arc<dyn Backend> = match profile.kind.as_str() {
        #[cfg(feature = "sqlite")]
        "sqlite" => {
            let path = db_override
                .map(str::to_string)
                .or_else(|| profile.path.clone())
                .map(|p| expand_tilde(&p))
                .unwrap_or_else(default_sqlite_path);
            Arc::new(crate::backend::sqlite::SqliteBackend::open(&path)?)
        }
        #[cfg(feature = "postgres")]
        "postgres" => {
            Arc::new(crate::backend::postgres::PgBackend::connect_profile(profile.clone()).await?)
        }
        other => bail!(
            "backend kind '{other}' is not available in this build of telex. \
             Reinstall with `cargo install telex --features {other}`."
        ),
    };
    if repair {
        backend.repair_schema().await?;
    } else {
        backend.init_schema().await?;
    }
    Ok(backend)
}

/// Build a backend for inspection. SQLite uses a read-only connection with no
/// journal/synchronous pragmas. Postgres skips `init_schema` but ordinary
/// profile connection may create a missing schema; use a restricted inspection role.
#[allow(unused_variables)]
pub async fn build_readonly(
    profile: &BackendProfile,
    db_override: Option<&str>,
) -> Result<Arc<dyn Backend>> {
    match profile.kind.as_str() {
        #[cfg(feature = "sqlite")]
        "sqlite" => {
            let path = db_override
                .map(str::to_string)
                .or_else(|| profile.path.clone())
                .map(|p| expand_tilde(&p))
                .unwrap_or_else(default_sqlite_path);
            let b = tokio::task::spawn_blocking(move || {
                crate::backend::sqlite::SqliteBackend::open_readonly(&path)
            })
            .await??;
            Ok(Arc::new(b))
        }
        #[cfg(feature = "postgres")]
        "postgres" => {
            let b = crate::backend::postgres::PgBackend::connect_profile(profile.clone()).await?;
            Ok(Arc::new(b))
        }
        other => bail!(
            "backend kind '{other}' is not available in this build of telex. \
             Reinstall with `cargo install telex --features {other}`."
        ),
    }
}

/// Observe only the exact store's detach record; never provision a missing schema or table.
pub async fn read_withdrawal_proof(
    profile: &BackendProfile,
    db_override: Option<&str>,
    session_id: &str,
    address: &str,
) -> Result<Option<crate::model::DetachTombstone>> {
    #[cfg(feature = "postgres")]
    if profile.kind == "postgres" {
        return crate::backend::postgres::PgBackend::read_withdrawal_proof(
            profile, session_id, address,
        )
        .await;
    }
    build_readonly(profile, db_override)
        .await?
        .detach_tombstone(session_id, address)
        .await
}

#[cfg(feature = "postgres")]
pub(crate) fn pg_transport_config(profile: &BackendProfile) -> Result<tokio_postgres::Config> {
    let url = profile
        .url
        .as_deref()
        .ok_or_else(|| anyhow!("postgres backend has no connection string"))?;
    let cfg: tokio_postgres::Config = url
        .parse()
        .context("parsing postgres connection string (expected a libpq URI or key=value DSN)")?;

    if let Some(path) = &profile.tls_ca_file {
        if !path.is_absolute() {
            bail!("tls_ca_file must be an absolute path");
        }
        if cfg.get_ssl_mode() != tokio_postgres::config::SslMode::Require {
            bail!("tls_ca_file requires sslmode=require in the postgres connection string");
        }
    }
    Ok(cfg)
}

#[cfg(feature = "postgres")]
pub async fn pg_connect_config(
    profile: &BackendProfile,
) -> Result<(tokio_postgres::Config, Option<String>)> {
    let mut cfg = pg_transport_config(profile)?;

    let auth = profile.auth.as_deref().unwrap_or("password");
    match auth {
        "password" => {
            if let Some(secret) = resolve_password(profile).await? {
                cfg.password(secret);
            } else if cfg.get_password().is_none() {
                bail!(
                    "postgres backend uses password auth but no password is configured \
                     (set --password-env, --password-command, or include it in the connection string)"
                );
            }
        }
        "entra" => {
            #[cfg(feature = "entra")]
            {
                let scope = profile
                    .entra_scope
                    .as_deref()
                    .unwrap_or(crate::credential::DEFAULT_ENTRA_SCOPE);
                let mode = profile.entra_cred.as_deref().unwrap_or("auto");
                let token = crate::credential::entra_token(scope, mode).await?;
                cfg.password(token);
            }
            #[cfg(not(feature = "entra"))]
            bail!(
                "this backend uses Entra auth, which requires a telex build with `--features entra`"
            );
        }
        other => bail!("unknown auth mode '{other}' (expected password or entra)"),
    }
    Ok((cfg, profile.schema.clone()))
}

#[cfg(feature = "postgres")]
async fn resolve_password(profile: &BackendProfile) -> Result<Option<String>> {
    if let Some(env) = &profile.password_env {
        let v =
            std::env::var(env).with_context(|| format!("reading password from env var {env}"))?;
        return Ok(Some(v));
    }
    if let Some(cmd) = &profile.password_command {
        return Ok(Some(run_command(cmd).await?));
    }
    Ok(None)
}

#[cfg(feature = "postgres")]
async fn run_command(cmd: &str) -> Result<String> {
    password_command::execute(cmd).await
}

fn default_sqlite_path() -> String {
    crate::config::telex_home()
        .map(|h| h.join("telex.db").to_string_lossy().to_string())
        .unwrap_or_else(|_| "telex.db".into())
}

// Only the sqlite path-resolution code calls `expand_tilde`; under non-sqlite feature sets
// (e.g. `--no-default-features --features postgres`) it is unreferenced, and the CI build runs
// with `-D warnings`, which would otherwise reject it as dead code.
#[cfg_attr(not(feature = "sqlite"), allow(dead_code))]
fn expand_tilde(p: &str) -> String {
    if let Some(rest) = p.strip_prefix("~/").or_else(|| p.strip_prefix("~\\")) {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest).to_string_lossy().to_string();
        }
    }
    p.to_string()
}

/// Redact an embedded password from a connection string for display.
fn redact_conn(conn: &str) -> String {
    let mut out = conn.to_string();
    // key=value DSN: password=...
    if let Some(idx) = out.to_ascii_lowercase().find("password=") {
        let start = idx + "password=".len();
        let end = out[start..]
            .find(|c: char| c.is_whitespace())
            .map(|e| start + e)
            .unwrap_or(out.len());
        out.replace_range(start..end, "***");
    }
    // URI userinfo: scheme://user:pass@host
    if let (Some(scheme_end), Some(at)) = (out.find("://"), out.find('@')) {
        let userinfo = &out[scheme_end + 3..at];
        if let Some(colon) = userinfo.find(':') {
            let pass_start = scheme_end + 3 + colon + 1;
            out.replace_range(pass_start..at, "***");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sqlite_profile(path: Option<&str>) -> BackendProfile {
        BackendProfile {
            kind: "sqlite".into(),
            path: path.map(str::to_string),
            url: None,
            auth: None,
            password_env: None,
            password_command: None,
            schema: None,
            entra_cred: None,
            tls_ca_file: None,
            entra_scope: None,
        }
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn private_ca_requires_mandatory_tls_and_isolates_daemon_connections() {
        let mut profile: BackendProfile = toml::from_str(
            r#"kind = "postgres"
               url = "host=db dbname=telex""#,
        )
        .unwrap();
        let original = store_key(&profile, None);
        assert!(pg_transport_config(&profile).is_ok());
        profile.tls_ca_file = Some(std::env::temp_dir().join("test-ca.pem"));
        assert_ne!(original, store_key(&profile, None));
        for url in [
            "host=db dbname=telex",
            "host=db sslmode=prefer",
            "host=db sslmode=disable",
        ] {
            profile.url = Some(url.into());
            assert!(pg_transport_config(&profile)
                .unwrap_err()
                .to_string()
                .contains("requires sslmode=require"));
        }
        profile.url = Some("host=db sslmode=require".into());
        assert!(pg_transport_config(&profile).is_ok());
        profile.tls_ca_file = Some("relative.pem".into());
        assert!(pg_transport_config(&profile).is_err());
    }

    #[test]
    fn store_key_keeps_absolute_sqlite_path() {
        let abs = if cfg!(windows) {
            r"C:\tmp\telex.db"
        } else {
            "/tmp/telex.db"
        };
        let p = sqlite_profile(Some(abs));
        assert_eq!(store_key(&p, None), format!("sqlite:{abs}"));
    }

    #[test]
    fn store_key_absolutizes_relative_sqlite_path() {
        let p = sqlite_profile(Some("telex.db"));
        let key = store_key(&p, None);
        let path = key.strip_prefix("sqlite:").expect("sqlite-prefixed key");
        assert!(
            std::path::Path::new(path).is_absolute(),
            "relative path should be absolutized, got {path}"
        );
        assert!(path.ends_with("telex.db"));
    }

    #[test]
    fn store_key_db_override_wins_over_profile_path() {
        let p = sqlite_profile(Some("/tmp/profile.db"));
        let key = store_key(
            &p,
            Some(if cfg!(windows) {
                r"C:\tmp\override.db"
            } else {
                "/tmp/override.db"
            }),
        );
        assert!(key.contains("override.db") && !key.contains("profile.db"));
    }

    #[test]
    fn store_key_postgres_includes_schema() {
        let mut p = sqlite_profile(None);
        p.kind = "postgres".into();
        p.url = Some("postgres://u@host:5432/db".into());
        p.schema = Some("tenant_a".into());
        let key = store_key(&p, None);
        assert!(key.starts_with("postgres:"), "key: {key}");
        assert!(
            key.ends_with("|tenant_a"),
            "schema must be in the key: {key}"
        );
    }
}
