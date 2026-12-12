//! Entra (Azure AD) credential acquisition for Postgres, behind the `entra` feature.
//! Uses the GA Azure SDK. The token is used as the Postgres password.

use anyhow::{Context, Result};
use azure_core::credentials::TokenCredential;

#[cfg(windows)]
#[derive(Debug)]
struct NoConsoleExecutor;

#[cfg(windows)]
#[async_trait::async_trait]
impl azure_identity::Executor for NoConsoleExecutor {
    async fn run(
        &self,
        program: &std::ffi::OsStr,
        args: &[&std::ffi::OsStr],
    ) -> std::io::Result<std::process::Output> {
        // CREATE_NO_WINDOW on the outer Telex process does not suppress a new SDK shell.
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        tokio::process::Command::new(program)
            .args(args)
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .await
    }
}

fn credential_executor() -> std::sync::Arc<dyn azure_identity::Executor> {
    #[cfg(windows)]
    {
        std::sync::Arc::new(NoConsoleExecutor)
    }
    #[cfg(not(windows))]
    {
        azure_identity::new_executor()
    }
}

/// Default scope for Azure Database for PostgreSQL Flexible Server with Entra auth.
pub const DEFAULT_ENTRA_SCOPE: &str = "https://ossrdbms-aad.database.windows.net/.default";

/// Fetch an Entra access token for `scope` using the selected credential mode:
/// - "auto" / "developer": developer tools chain (Azure CLI / azd login) — local dev.
/// - "cli": Azure CLI credential only.
/// - "managed": managed identity — for devboxes/VMs/servers with an assigned identity.
pub async fn entra_token(scope: &str, mode: &str) -> Result<String> {
    let scopes = [scope];
    let token = match mode {
        "cli" => {
            let cred = azure_identity::AzureCliCredential::new(Some(
                azure_identity::AzureCliCredentialOptions {
                    executor: Some(credential_executor()),
                    ..Default::default()
                },
            ))
            .context("creating Azure CLI credential")?;
            cred.get_token(&scopes, None).await
        }
        "managed" => {
            let cred = azure_identity::ManagedIdentityCredential::new(None)
                .context("creating managed identity credential")?;
            cred.get_token(&scopes, None).await
        }
        _ => {
            let cred = azure_identity::DeveloperToolsCredential::new(Some(
                azure_identity::DeveloperToolsCredentialOptions {
                    executor: Some(credential_executor()),
                },
            ))
            .context("creating developer tools credential")?;
            cred.get_token(&scopes, None).await
        }
    }
    .context("acquiring Entra access token")?;
    Ok(token.token.secret().to_string())
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use azure_identity::Executor;
    use std::{ffi::OsStr, fs, process::Command};

    #[link(name = "kernel32")]
    extern "system" {
        fn GetConsoleWindow() -> isize;
    }

    #[test]
    #[ignore = "subprocess fixture invoked by the credential regression test"]
    fn console_probe() {
        assert_eq!(
            unsafe { GetConsoleWindow() },
            0,
            "credential helper has a console window"
        );
        let root = std::env::var_os("TELEX_ENTRA_TEST_ROOT").unwrap();
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(std::path::PathBuf::from(root).join("probes"))
            .unwrap();
        use std::io::Write;
        writeln!(file, "no-console").unwrap();
    }

    #[tokio::test]
    #[ignore = "isolated no-console host invoked by the credential regression test"]
    async fn credential_host() {
        assert_eq!(unsafe { GetConsoleWindow() }, 0);
        let root = std::path::PathBuf::from(std::env::var_os("TELEX_ENTRA_TEST_ROOT").unwrap());
        let exe = std::env::current_exe().unwrap();
        let probe_args = [
            OsStr::new("--exact"),
            OsStr::new("credential::tests::console_probe"),
            OsStr::new("--ignored"),
            OsStr::new("--nocapture"),
        ];
        // Negative control: the SDK default allocates a console from this same detached host.
        let output = azure_identity::new_executor()
            .run(exe.as_os_str(), &probe_args)
            .await
            .unwrap();
        assert!(!output.status.success());
        assert!(!root.join("probes").exists());

        let mode = std::env::var("TELEX_ENTRA_TEST_MODE").unwrap();
        for token in ["fixture-first", "fixture-refreshed"] {
            fs::write(
                root.join("token.json"),
                format!(
                    r#"{{"accessToken":"{token}","tokenType":"Bearer","expires_on":4102444800,"token":"{token}","expiresOn":"2100-01-01T00:00:00Z"}}"#
                ),
            )
            .unwrap();
            assert_eq!(
                entra_token(DEFAULT_ENTRA_SCOPE, &mode).await.unwrap(),
                token
            );
        }
        assert_eq!(
            fs::read_to_string(root.join("probes")).unwrap(),
            "no-console\nno-console\n"
        );

        fs::write(
            root.join("az.cmd"),
            "@echo off\r\necho fixture-auth-error 1>&2\r\nexit /b 7\r\n",
        )
        .unwrap();
        let error = entra_token(DEFAULT_ENTRA_SCOPE, "cli").await.unwrap_err();
        assert!(format!("{error:#}").contains("fixture-auth-error"));

        let error = NoConsoleExecutor
            .run(OsStr::new("telex-nonexistent-credential-helper.exe"), &[])
            .await
            .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
    }

    #[test]
    fn sdk_credentials_and_refresh_do_not_create_consoles() {
        use std::os::windows::process::CommandExt;
        for (mode, fallback) in [("cli", false), ("auto", false), ("developer", true)] {
            let root = std::env::temp_dir().join(format!(
                "telex-entra-console-{}-{mode}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::create_dir(&root).unwrap();
            let exe = std::env::current_exe().unwrap();
            let wrapper = format!(
                "@echo off\r\n\"{}\" --exact credential::tests::console_probe --ignored --nocapture >nul\r\nif errorlevel 1 exit /b 1\r\ntype \"{}\"\r\n",
                exe.display(),
                root.join("token.json").display()
            );
            fs::write(
                root.join("az.cmd"),
                if fallback { "@exit /b 1\r\n" } else { &wrapper },
            )
            .unwrap();
            fs::write(root.join("azd.cmd"), &wrapper).unwrap();
            let path = std::env::join_paths(
                std::iter::once(root.clone())
                    .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
            )
            .unwrap();
            let output = Command::new(&exe)
                .args([
                    "--exact",
                    "credential::tests::credential_host",
                    "--ignored",
                    "--nocapture",
                ])
                .env("TELEX_ENTRA_TEST_ROOT", &root)
                .env("TELEX_ENTRA_TEST_MODE", mode)
                .env("PATH", path)
                .creation_flags(0x0000_0008) // DETACHED_PROCESS: no inherited console.
                .output()
                .unwrap();
            fs::remove_dir_all(&root).unwrap();
            assert!(
                output.status.success(),
                "{mode} fixture failed: {}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
}
