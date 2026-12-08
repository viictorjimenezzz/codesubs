pub mod login;
pub mod reset;
pub mod usage;

use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use serde_json::Value;

use crate::providers::{CredentialLocation, Executable, ProviderBackend};
use crate::runtime::{ProcessOutput, create_private_dir, run};
use crate::{
    AccountStatus, Error, LoginProgress, LoginRequest, Provider, ProviderCapabilities, Result,
};

pub struct ClaudeBackend {
    executable: Executable,
    use_system_keychain: bool,
}

impl Default for ClaudeBackend {
    fn default() -> Self {
        Self {
            executable: Executable::Discover,
            use_system_keychain: cfg!(target_os = "macos"),
        }
    }
}

impl ClaudeBackend {
    /// Uses an explicitly supplied executable without invoking the system
    /// Keychain or reset-balance probe. For system credentials, use Default.
    pub fn new(executable: Option<PathBuf>) -> Self {
        Self {
            executable: Executable::Explicit(executable),
            use_system_keychain: false,
        }
    }

    async fn command<const N: usize>(
        &self,
        home: &Path,
        arguments: [&str; N],
        timeout: u64,
        label: &str,
    ) -> Result<ProcessOutput> {
        let executable = self
            .executable()
            .ok_or(Error::ExecutableNotFound(Provider::Claude))?;
        create_private_dir(home)?;
        run(
            &executable,
            arguments,
            Some((Provider::Claude, home)),
            None,
            Duration::from_secs(timeout),
            label,
        )
        .await
    }

    async fn auth_status(&self, home: &Path) -> Result<Value> {
        let output = self
            .command(home, ["auth", "status", "--json"], 30, "Claude auth status")
            .await?;
        let payload = serde_json::from_slice::<Value>(&output.stdout).map_err(|_| {
            Error::Provider(format!(
                "Claude Code returned unreadable auth status ({}).",
                output.status
            ))
        })?;
        if payload["loggedIn"].as_bool() != Some(true) {
            return Err(Error::Provider(
                "This Claude account needs to be connected again.".into(),
            ));
        }
        if !output.status.success() {
            return Err(Error::Provider(format!(
                "Claude Code auth status failed ({}).",
                output.status
            )));
        }
        if payload["authMethod"].as_str() != Some("claude.ai")
            && payload["subscriptionType"].as_str().is_none()
        {
            return Err(Error::Provider(
                "This Claude account is not signed in with a subscription.".into(),
            ));
        }
        Ok(payload)
    }

    #[cfg(target_os = "macos")]
    async fn reset_balance(&self, home: &Path) -> Option<crate::ResetCredits> {
        if !self.use_system_keychain {
            return None;
        }
        let version = self
            .command(home, ["--version"], 10, "Claude Code version")
            .await
            .ok()?;
        if !version.status.success() {
            return None;
        }
        let version = std::str::from_utf8(&version.stdout)
            .ok()?
            .split_whitespace()
            .next()?;
        let parts: Vec<_> = version.split('.').collect();
        if parts.len() != 3
            || !parts
                .iter()
                .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
        {
            return None;
        }
        reset::read(home, version).await
    }
}

/// Claude reports Ultra accounts as `max` in `auth status`; the profile cached
/// in `.claude.json` carries the real plan name.
fn profile_plan(home: &Path) -> Option<String> {
    let bytes = std::fs::read(home.join(".claude.json")).ok()?;
    let config = serde_json::from_slice::<Value>(&bytes).ok()?;
    plan_from_profile(&config)
}

fn plan_from_profile(config: &Value) -> Option<String> {
    let name = config["oauthAccount"]["planDisplayName"].as_str()?.trim();
    (!name.is_empty()).then(|| name.to_lowercase())
}

/// Ensures Claude Code skips the first-run onboarding/login prompt after
/// `codesubs add` or `codesubs reconnect` writes OAuth credentials.
fn mark_onboarding_complete(home: &Path) {
    let path = home.join(".claude.json");
    let mut config = std::fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    if let Some(object) = config.as_object_mut() {
        object.insert("hasCompletedOnboarding".into(), Value::Bool(true));
        if let Ok(bytes) = serde_json::to_vec_pretty(&config) {
            let _ = std::fs::write(&path, bytes);
        }
    }
}

#[async_trait]
impl ProviderBackend for ClaudeBackend {
    fn provider(&self) -> Provider {
        Provider::Claude
    }

    fn executable(&self) -> Option<PathBuf> {
        self.executable.path(self.provider())
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            read_reset_balance: self.use_system_keychain,
            redeem_reset: false,
        }
    }

    async fn status(&self, home: &Path, _refreshing_token: bool) -> Result<AccountStatus> {
        let auth = self.auth_status(home).await?;
        // /usage is a local CLI command and does not perform a model request.
        let output = self
            .command(
                home,
                [
                    "-p",
                    "/usage",
                    "--output-format",
                    "json",
                    "--no-session-persistence",
                    "--setting-sources",
                    "project",
                ],
                90,
                "Claude /usage",
            )
            .await?;
        let usage = serde_json::from_slice::<Value>(&output.stdout).map_err(|_| {
            Error::Provider(format!(
                "Claude Code returned unreadable /usage output ({}).",
                output.status
            ))
        })?;
        if !output.status.success() || usage["is_error"].as_bool() == Some(true) {
            return Err(Error::Provider(format!(
                "Claude Code could not read subscription usage ({}).",
                output.status
            )));
        }
        let text = usage["result"].as_str().ok_or_else(|| {
            Error::Provider("Claude Code did not return a subscription usage result.".into())
        })?;
        let quota = usage::quota(text, Utc::now()).ok_or_else(|| {
            Error::Provider("Claude Code did not return quota for this account.".into())
        })?;
        #[cfg(target_os = "macos")]
        let quota = crate::QuotaSnapshot {
            reset_credits: self.reset_balance(home).await,
            ..quota
        };
        Ok(AccountStatus {
            email: auth["email"].as_str().map(str::to_owned),
            plan: profile_plan(home)
                .or_else(|| auth["subscriptionType"].as_str().map(str::to_owned)),
            quota,
        })
    }

    async fn verify_credentials(&self, home: &Path) -> Result<()> {
        self.auth_status(home).await.map(|_| ())
    }

    async fn login(&self, request: LoginRequest, progress: LoginProgress) -> Result<()> {
        let executable = self
            .executable()
            .ok_or(Error::ExecutableNotFound(Provider::Claude))?;
        let home = request.home.clone();
        login::run(&executable, request, progress).await?;
        mark_onboarding_complete(&home);
        Ok(())
    }

    async fn stage_credentials(
        &self,
        source: CredentialLocation<'_>,
        destination: &Path,
    ) -> Result<()> {
        #[cfg(target_os = "macos")]
        {
            if self.use_system_keychain {
                return crate::platform::keychain::stage(source, destination).await;
            }
            match source {
                CredentialLocation::Default => Err(Error::Unsupported(
                    "Adopting the default Claude login requires the macOS Keychain.".into(),
                )),
                CredentialLocation::Home(_) => Ok(()),
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            match source {
                CredentialLocation::Default => {
                    if let Some(source_file) = credentials_file::path(CredentialLocation::Default) {
                        credentials_file::stage(&source_file, destination)?;
                    }
                    Ok(())
                }
                CredentialLocation::Home(_) => Ok(()),
            }
        }
    }

    async fn has_credentials(&self, location: CredentialLocation<'_>) -> Result<bool> {
        #[cfg(target_os = "macos")]
        {
            if self.use_system_keychain {
                return crate::platform::keychain::has_credentials(location).await;
            }
            Ok(false)
        }
        #[cfg(not(target_os = "macos"))]
        {
            credentials_file::has(location)
        }
    }

    async fn remove_credentials(&self, location: CredentialLocation<'_>) -> Result<()> {
        #[cfg(target_os = "macos")]
        {
            if self.use_system_keychain {
                return crate::platform::keychain::remove(location).await;
            }
            Ok(())
        }
        #[cfg(not(target_os = "macos"))]
        {
            credentials_file::remove(location)
        }
    }
}

#[cfg(any(not(target_os = "macos"), test))]
mod credentials_file {
    use std::fs::{self, OpenOptions};
    use std::io::{self, Write};
    #[cfg(unix)]
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    use std::path::{Path, PathBuf};

    use crate::providers::CredentialLocation;
    use crate::runtime::create_private_dir;
    use crate::{Error, Result};

    pub(super) const FILE_NAME: &str = ".credentials.json";

    pub(super) fn path(location: CredentialLocation<'_>) -> Option<PathBuf> {
        match location {
            CredentialLocation::Default => {
                std::env::home_dir().map(|home| home.join(".claude").join(FILE_NAME))
            }
            CredentialLocation::Home(home) => Some(home.join(FILE_NAME)),
        }
    }

    pub(super) fn has(location: CredentialLocation<'_>) -> Result<bool> {
        let Some(file) = path(location) else {
            return Ok(false);
        };
        match fs::symlink_metadata(&file) {
            Ok(metadata) => Ok(metadata.is_file()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    pub(super) fn remove(location: CredentialLocation<'_>) -> Result<()> {
        let Some(file) = path(location) else {
            return Ok(());
        };
        match fs::remove_file(&file) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    pub(super) fn stage(source: &Path, destination: &Path) -> Result<()> {
        let bytes = match fs::read(source) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        create_private_dir(destination)?;
        let destination_file = destination.join(FILE_NAME);
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options.open(&destination_file).map_err(|error| {
            if error.kind() == io::ErrorKind::AlreadyExists {
                Error::Provider("The destination Claude credential file already exists.".into())
            } else {
                error.into()
            }
        })?;
        let write = (|| -> io::Result<()> {
            #[cfg(unix)]
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
            file.write_all(&bytes)?;
            file.sync_all()
        })();
        if let Err(error) = write {
            let _ = fs::remove_file(&destination_file);
            return Err(error.into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod plan_tests {
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    use serde_json::json;

    use super::{credentials_file, plan_from_profile};
    use crate::Error;
    use crate::providers::CredentialLocation;

    #[test]
    fn profile_plan_name_is_lowercased() {
        let config = json!({"oauthAccount": {"planDisplayName": "Ultra"}});
        assert_eq!(plan_from_profile(&config).as_deref(), Some("ultra"));
    }

    #[test]
    fn missing_or_blank_profile_plan_falls_back() {
        assert_eq!(plan_from_profile(&json!({})), None);
        let blank = json!({"oauthAccount": {"planDisplayName": " "}});
        assert_eq!(plan_from_profile(&blank), None);
    }

    #[test]
    fn file_credentials_stage_detect_and_remove() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp
            .path()
            .join("default")
            .join(credentials_file::FILE_NAME);
        let destination = temp.path().join("account");

        // Missing source is a no-op.
        credentials_file::stage(&source, &destination).unwrap();
        assert!(!credentials_file::has(CredentialLocation::Home(&destination)).unwrap());

        fs::create_dir_all(source.parent().unwrap()).unwrap();
        fs::write(&source, br#"{"claudeAiOauth":{"accessToken":"tok"}}"#).unwrap();

        credentials_file::stage(&source, &destination).unwrap();
        assert!(credentials_file::has(CredentialLocation::Home(&destination)).unwrap());

        let staged = destination.join(credentials_file::FILE_NAME);
        assert_eq!(
            fs::read(&staged).unwrap(),
            br#"{"claudeAiOauth":{"accessToken":"tok"}}"#
        );
        #[cfg(unix)]
        assert_eq!(
            fs::metadata(&staged).unwrap().permissions().mode() & 0o777,
            0o600
        );

        // Refuses to overwrite an existing destination credential file.
        assert!(matches!(
            credentials_file::stage(&source, &destination),
            Err(Error::Provider(_))
        ));

        credentials_file::remove(CredentialLocation::Home(&destination)).unwrap();
        assert!(!credentials_file::has(CredentialLocation::Home(&destination)).unwrap());
        // Removing a missing credential file is idempotent.
        credentials_file::remove(CredentialLocation::Home(&destination)).unwrap();
    }
}
