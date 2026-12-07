use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;

pub fn service_name(config_directory: &str) -> String {
    let normalized: String = config_directory.nfc().collect();
    let digest = Sha256::digest(normalized.as_bytes());
    format!(
        "Claude Code-credentials-{:02x}{:02x}{:02x}{:02x}",
        digest[0], digest[1], digest[2], digest[3]
    )
}

#[cfg(target_os = "macos")]
pub(crate) use macos::{
    has_credentials, read, read_secret, remove, remove_secret, stage, store_secret,
};

#[cfg(all(unix, not(target_os = "macos")))]
pub(crate) use unix_file::{read_secret, remove_secret, store_secret};

/// The Keychain service holding an API-key account's secret.
pub fn gateway_service(reference: &str) -> String {
    format!("codesubs-api-{reference}")
}

#[cfg(unix)]
fn validate_secret(secret: &str) -> crate::Result<()> {
    if secret.is_empty() || !secret.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err(crate::Error::InvalidInput(
            "an API key must be printable ASCII without spaces".into(),
        ));
    }
    Ok(())
}

#[cfg(not(unix))]
pub(crate) async fn store_secret(_: &str, _: &str) -> crate::Result<()> {
    Err(unsupported())
}

#[cfg(not(unix))]
pub(crate) async fn read_secret(_: &str) -> crate::Result<Option<String>> {
    Err(unsupported())
}

#[cfg(not(unix))]
pub(crate) async fn remove_secret(_: &str) -> crate::Result<()> {
    Err(unsupported())
}

#[cfg(not(unix))]
fn unsupported() -> crate::Error {
    crate::Error::Unsupported("API keys are stored in the platform secret store.".into())
}

#[cfg(any(all(unix, not(target_os = "macos")), all(test, unix)))]
mod unix_file {
    #[cfg(all(unix, not(target_os = "macos")))]
    use std::env;
    use std::ffi::OsString;
    use std::fmt::Write as _;
    use std::fs::{self, DirBuilder, OpenOptions, Permissions};
    use std::io::{self, Read, Write};
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
    use std::path::{Path, PathBuf};

    use crate::{Error, Result};

    use super::validate_secret;

    #[cfg(all(unix, not(target_os = "macos")))]
    pub async fn store_secret(service: &str, secret: &str) -> Result<()> {
        store_secret_in(&secrets_dir()?, service, secret)
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    pub async fn read_secret(service: &str) -> Result<Option<String>> {
        read_secret_in(&secrets_dir()?, service)
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    pub async fn remove_secret(service: &str) -> Result<()> {
        remove_secret_in(&secrets_dir()?, service)
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    fn secrets_dir() -> Result<PathBuf> {
        secrets_dir_from(
            env::var_os("CODESUBS_SECRETS_DIR"),
            env::var_os("XDG_CONFIG_HOME"),
            env::home_dir(),
        )
    }

    pub(super) fn secrets_dir_from(
        codesubs_secrets_dir: Option<OsString>,
        xdg_config_home: Option<OsString>,
        home_dir: Option<PathBuf>,
    ) -> Result<PathBuf> {
        if let Some(dir) = codesubs_secrets_dir.filter(|value| !value.is_empty()) {
            return Ok(PathBuf::from(dir));
        }
        if let Some(xdg) = xdg_config_home.filter(|value| !value.is_empty()) {
            return Ok(PathBuf::from(xdg).join("codesubs").join("secrets"));
        }
        let home = home_dir.ok_or_else(|| {
            Error::InvalidInput("could not locate the current user's home directory".into())
        })?;
        Ok(home.join(".config").join("codesubs").join("secrets"))
    }

    pub(super) fn store_secret_in(dir: &Path, service: &str, secret: &str) -> Result<()> {
        validate_secret(secret)?;
        let path = dir.join(sanitize_service(service)?);
        ensure_secrets_dir(dir)?;
        let mut stage = tempfile::NamedTempFile::new_in(dir)?;
        stage
            .as_file()
            .set_permissions(Permissions::from_mode(0o600))?;
        stage.write_all(secret.as_bytes())?;
        stage.as_file().sync_all()?;
        stage.persist(&path).map_err(|error| error.error)?;
        Ok(())
    }

    pub(super) fn read_secret_in(dir: &Path, service: &str) -> Result<Option<String>> {
        let path = dir.join(sanitize_service(service)?);
        let mut file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        if !file.metadata()?.is_file() {
            return Err(Error::InvalidInput(format!(
                "expected a regular secret file at {}",
                path.display()
            )));
        }
        let mut raw = String::new();
        file.read_to_string(&mut raw)?;
        let secret = raw.trim_end_matches(['\r', '\n']).to_owned();
        Ok((!secret.is_empty()).then_some(secret))
    }

    pub(super) fn remove_secret_in(dir: &Path, service: &str) -> Result<()> {
        let path = dir.join(sanitize_service(service)?);
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    fn ensure_secrets_dir(dir: &Path) -> Result<()> {
        DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        if !fs::symlink_metadata(dir)?.is_dir() {
            return Err(Error::InvalidInput(format!(
                "expected a directory at {}",
                dir.display()
            )));
        }
        fs::set_permissions(dir, Permissions::from_mode(0o700))?;
        Ok(())
    }

    fn sanitize_service(service: &str) -> Result<String> {
        if service.is_empty() {
            return Err(Error::InvalidInput(
                "secret service name must not be empty".into(),
            ));
        }
        let mut name = String::with_capacity(service.len());
        for byte in service.bytes() {
            if byte.is_ascii_alphanumeric() || byte == b'-' {
                name.push(byte as char);
            } else {
                write!(&mut name, "_{byte:02x}").expect("writing to a string");
            }
        }
        Ok(name)
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::env;
    use std::fmt::Write;
    use std::path::Path;
    use std::time::Duration;

    use crate::providers::CredentialLocation;
    use crate::runtime::{ProcessOutput, run};
    use crate::{Error, Result};

    use super::{service_name, validate_secret};

    const NOT_FOUND: i32 = 44; // Low eight bits of errSecItemNotFound.
    const SECURITY: &str = "/usr/bin/security";

    pub async fn read(location: CredentialLocation<'_>) -> Result<Option<Vec<u8>>> {
        read_service(&service(location)?).await
    }

    pub async fn stage(source: CredentialLocation<'_>, destination: &Path) -> Result<()> {
        let source_service = service(source)?;
        let destination = service(CredentialLocation::Home(destination))?;
        if service_exists(&destination).await? {
            return Err(Error::Provider(
                "The destination Claude Keychain entry already exists.".into(),
            ));
        }
        let Some(secret) = read_service(&source_service).await? else {
            return match source {
                CredentialLocation::Default => Err(Error::Provider(
                    "The default Claude login has no Keychain entry to adopt.".into(),
                )),
                CredentialLocation::Home(_) => Ok(()),
            };
        };

        let account = account_name();
        // The secret goes only over a pipe. Omitting -U makes adding atomic
        // when another process creates an entry after the existence check.
        let mut command =
            format!("add-generic-password -a \"{account}\" -s \"{destination}\" -X \"");
        for byte in &secret {
            write!(&mut command, "{byte:02x}").expect("writing to a string");
        }
        command.push_str("\"\n");
        if command.len() >= 4096 {
            return Err(Error::Provider(
                "The Claude credential exceeds the macOS Keychain tool's safe input length.".into(),
            ));
        }
        let result = security(["-i"], Some(command.as_bytes())).await?;
        if !result.status.success() {
            return Err(status_error("stage", &result));
        }
        if read_service(&destination).await?.as_deref() != Some(secret.as_slice()) {
            return Err(Error::Provider(
                "The staged Claude credential could not be verified.".into(),
            ));
        }
        Ok(())
    }

    pub async fn has_credentials(location: CredentialLocation<'_>) -> Result<bool> {
        service_exists(&service(location)?).await
    }

    pub async fn remove(location: CredentialLocation<'_>) -> Result<()> {
        remove_secret(&service(location)?).await
    }

    /// Plain API keys are stored with a marker so a key made only of hex
    /// digits is never mistaken for the hex form `security` prints for
    /// non-ASCII entries.
    const SECRET_MARKER: &str = "codesubs-key:";

    pub async fn store_secret(service: &str, secret: &str) -> Result<()> {
        validate_secret(secret)?;
        let mut command = format!(
            "add-generic-password -U -a \"{}\" -s \"{service}\" -X \"",
            account_name()
        );
        for byte in format!("{SECRET_MARKER}{secret}").bytes() {
            write!(&mut command, "{byte:02x}").expect("writing to a string");
        }
        command.push_str("\"\n");
        let result = security(["-i"], Some(command.as_bytes())).await?;
        if !result.status.success() {
            return Err(status_error("store", &result));
        }
        Ok(())
    }

    pub async fn read_secret(service: &str) -> Result<Option<String>> {
        Ok(read_service(service)
            .await?
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .and_then(|text| text.strip_prefix(SECRET_MARKER).map(str::to_owned)))
    }

    pub async fn remove_secret(service: &str) -> Result<()> {
        let account = account_name();
        let result = security(
            ["delete-generic-password", "-a", &account, "-s", service],
            None,
        )
        .await?;
        if result.status.success() || result.status.code() == Some(NOT_FOUND) {
            return Ok(());
        }
        Err(status_error("remove", &result))
    }

    async fn service_exists(service: &str) -> Result<bool> {
        let account = account_name();
        let result = security(
            ["find-generic-password", "-a", &account, "-s", service],
            None,
        )
        .await?;
        if result.status.success() {
            Ok(true)
        } else if result.status.code() == Some(NOT_FOUND) {
            Ok(false)
        } else {
            Err(status_error("find", &result))
        }
    }

    async fn read_service(service: &str) -> Result<Option<Vec<u8>>> {
        let account = account_name();
        let mut result = security(
            ["find-generic-password", "-a", &account, "-s", service, "-w"],
            None,
        )
        .await?;
        if result.status.code() == Some(NOT_FOUND) {
            return Ok(None);
        }
        if !result.status.success() {
            return Err(status_error("read", &result));
        }
        if result.stdout.last() == Some(&b'\n') {
            result.stdout.pop();
        }
        // security renders non-ASCII entries as hex. A plain Claude
        // credential is a JSON object and cannot be composed solely of hex.
        let secret = decode_hex(&result.stdout).unwrap_or(result.stdout);
        Ok(Some(secret))
    }

    async fn security<const N: usize>(
        args: [&str; N],
        input: Option<&[u8]>,
    ) -> Result<ProcessOutput> {
        run(
            Path::new(SECURITY),
            args,
            None,
            input,
            Duration::from_secs(20),
            "macOS Keychain operation",
        )
        .await
    }

    fn status_error(action: &str, result: &ProcessOutput) -> Error {
        Error::Provider(format!(
            "Could not {action} the Keychain entry ({0}).",
            result.status
        ))
    }

    fn service(location: CredentialLocation<'_>) -> Result<String> {
        match location {
            CredentialLocation::Default => Ok("Claude Code-credentials".to_owned()),
            CredentialLocation::Home(home) => {
                let config_directory = home.to_str().ok_or_else(|| {
                    Error::Provider("The Claude configuration directory is not valid UTF-8.".into())
                })?;
                Ok(service_name(config_directory))
            }
        }
    }

    fn account_name() -> String {
        let user = env::var("USER").ok().or_else(|| {
            let id = std::process::Command::new("/usr/bin/id")
                .arg("-un")
                .output()
                .ok()?;
            id.status
                .success()
                .then(|| String::from_utf8_lossy(&id.stdout).trim().to_owned())
        });
        user.filter(|user| {
            !user.is_empty()
                && user
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
        })
        .unwrap_or_else(|| "claude-code-user".to_owned())
    }

    fn decode_hex(bytes: &[u8]) -> Option<Vec<u8>> {
        if bytes.is_empty() || !bytes.len().is_multiple_of(2) {
            return None;
        }
        bytes
            .chunks_exact(2)
            .map(|pair| {
                let hi = (pair[0] as char).to_digit(16)?;
                let lo = (pair[1] as char).to_digit(16)?;
                Some((hi * 16 + lo) as u8)
            })
            .collect()
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::ffi::OsString;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    use crate::Error;

    use super::{gateway_service, unix_file};

    #[test]
    fn unix_file_store_read_remove_and_permissions() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("secrets");
        let service = gateway_service("melious/default");

        assert_eq!(unix_file::read_secret_in(&dir, &service).unwrap(), None);

        unix_file::store_secret_in(&dir, &service, "sk-first").unwrap();
        assert_eq!(
            fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );

        let entries: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(entries.len(), 1);
        assert_eq!(
            fs::metadata(&entries[0]).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            unix_file::read_secret_in(&dir, &service)
                .unwrap()
                .as_deref(),
            Some("sk-first")
        );

        // Overwrite replaces the secret atomically and keeps 0600 permissions.
        unix_file::store_secret_in(&dir, &service, "sk-second").unwrap();
        assert_eq!(
            unix_file::read_secret_in(&dir, &service)
                .unwrap()
                .as_deref(),
            Some("sk-second")
        );
        assert_eq!(
            fs::metadata(&entries[0]).unwrap().permissions().mode() & 0o777,
            0o600
        );

        // Distinct service names with path characters do not collide or escape.
        unix_file::store_secret_in(&dir, "../escape", "sk-escape").unwrap();
        assert_eq!(
            unix_file::read_secret_in(&dir, "../escape")
                .unwrap()
                .as_deref(),
            Some("sk-escape")
        );
        assert!(!temp.path().join("escape").exists());

        unix_file::remove_secret_in(&dir, &service).unwrap();
        assert_eq!(unix_file::read_secret_in(&dir, &service).unwrap(), None);
        // Removing a missing secret is idempotent.
        unix_file::remove_secret_in(&dir, &service).unwrap();
    }

    #[test]
    fn unix_file_rejects_invalid_secrets_and_service_names() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("secrets");

        for bad_secret in ["", "sk with space", "sk\nnewline"] {
            assert!(matches!(
                unix_file::store_secret_in(&dir, "codesubs-api-test/default", bad_secret),
                Err(Error::InvalidInput(_))
            ));
        }
        assert!(!dir.exists());
        assert!(matches!(
            unix_file::store_secret_in(&dir, "", "sk-valid"),
            Err(Error::InvalidInput(_))
        ));
    }

    #[test]
    fn unix_file_secrets_dir_precedence() {
        assert_eq!(
            unix_file::secrets_dir_from(
                Some(OsString::from("/custom/secrets")),
                Some(OsString::from("/xdg")),
                Some(PathBuf::from("/home/user")),
            )
            .unwrap(),
            PathBuf::from("/custom/secrets")
        );
        assert_eq!(
            unix_file::secrets_dir_from(
                Some(OsString::new()),
                Some(OsString::from("/xdg")),
                Some(PathBuf::from("/home/user")),
            )
            .unwrap(),
            PathBuf::from("/xdg/codesubs/secrets")
        );
        assert_eq!(
            unix_file::secrets_dir_from(
                None,
                Some(OsString::new()),
                Some(PathBuf::from("/home/user"))
            )
            .unwrap(),
            PathBuf::from("/home/user/.config/codesubs/secrets")
        );
        assert!(matches!(
            unix_file::secrets_dir_from(None, None, None),
            Err(Error::InvalidInput(_))
        ));
    }
}
