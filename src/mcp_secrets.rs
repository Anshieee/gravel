//! The secret store behind a sensitive MCP variable: upstream
//! `ServerSecretStore` and `mcpServerSecrets`.
//!
//! Upstream never keeps a sensitive value in `settings.json`. The row holds
//! `{ "value": "", "valueRedacted": true }` and the value lives in
//! `<state>/secrets/<name>.bin` - directory 0700, file 0600, written to a temp
//! file and renamed (`apps/server/src/auth/ServerSecretStore.ts`). Every client
//! read passes through `redactMcpServerSecrets`, and session preparation
//! materialises the value, so a provider session gets the real one while the
//! settings file, the settings API and the page only ever see the redacted row.
//!
//! The name is upstream's `mcpServerSecretName`:
//! `mcp-<env|project-<b64 id>>-<b64 server>-<env|header|oauth>-<b64 variable>`,
//! base64url without padding. Only the environment's own servers exist here, so
//! the owner segment is always `env`.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use base64::Engine as _;

/// Where the files live, under the data directory (upstream `secrets/`).
pub(crate) const DIRECTORY: &str = "secrets";

/// The owner segment for the environment's own servers.
pub(crate) const ENVIRONMENT: &str = "env";

#[derive(Clone, Debug)]
pub(crate) struct SecretStore {
    root: Option<PathBuf>,
}

fn b64(text: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(text.as_bytes())
}

/// One variable's file name. `kind` is `env` for a stdio server's environment or
/// `header` for an http server's headers.
pub(crate) fn secret_name(owner: &str, server: &str, kind: &str, variable: &str) -> String {
    format!("mcp-{owner}-{}-{kind}-{}", b64(server), b64(variable))
}

impl SecretStore {
    pub(crate) fn new(data_dir: &Path) -> Self {
        let root = if data_dir.as_os_str().is_empty() {
            None
        } else {
            Some(data_dir.join(DIRECTORY))
        };
        Self { root }
    }

    fn path(&self, name: &str) -> Option<PathBuf> {
        self.root.as_ref().map(|root| root.join(format!("{name}.bin")))
    }

    /// The stored value, or `None` when nothing is stored under that name.
    pub(crate) fn read(&self, name: &str) -> Option<String> {
        let path = self.path(name)?;
        let bytes = fs::read(path).ok()?;
        String::from_utf8(bytes).ok()
    }

    /// Write one value: the directory 0700, the file 0600, a temp file in the
    /// same directory renamed over the target so a reader never sees a partial
    /// value.
    pub(crate) fn write(&self, name: &str, value: &str) -> Result<(), String> {
        let Some(root) = self.root.as_ref() else {
            return Err("This host has no data directory to keep a secret in.".to_string());
        };
        private_directory(root)?;
        let target = root.join(format!("{name}.bin"));
        let temp = root.join(format!(".{name}.{}.tmp", std::process::id()));
        let _ = fs::remove_file(&temp);
        let write = || -> std::io::Result<()> {
            let mut options = fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&temp)?;
            file.write_all(value.as_bytes())?;
            file.sync_all()
        };
        if let Err(error) = write() {
            let _ = fs::remove_file(&temp);
            return Err(format!("Could not write the secret: {error}"));
        }
        if let Err(error) = fs::rename(&temp, &target) {
            let _ = fs::remove_file(&temp);
            return Err(format!("Could not store the secret: {error}"));
        }
        Ok(())
    }

    /// Drop one value. Absent is the same as dropped.
    pub(crate) fn remove(&self, name: &str) {
        if let Some(path) = self.path(name) {
            let _ = fs::remove_file(path);
        }
    }
}

fn private_directory(path: &Path) -> Result<(), String> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(path)
        .map_err(|error| format!("Could not create {}: {error}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_value_is_written_private_and_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let store = SecretStore::new(dir.path());
        let name = secret_name(ENVIRONMENT, "docs", "header", "Authorization");
        assert_eq!(name, "mcp-env-ZG9jcw-header-QXV0aG9yaXphdGlvbg");
        store.write(&name, "Bearer sk-live-2f9c41").unwrap();
        assert_eq!(store.read(&name).as_deref(), Some("Bearer sk-live-2f9c41"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let root = dir.path().join(DIRECTORY);
            assert_eq!(
                fs::metadata(&root).unwrap().permissions().mode() & 0o777,
                0o700,
                "the store is 0700"
            );
            let file = fs::metadata(root.join(format!("{name}.bin"))).unwrap();
            assert_eq!(file.permissions().mode() & 0o777, 0o600, "a secret is 0600");
        }

        // No temp file is left behind by the rename.
        let leftovers: Vec<_> = fs::read_dir(dir.path().join(DIRECTORY))
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[test]
    fn a_second_write_replaces_the_first() {
        let dir = tempfile::tempdir().unwrap();
        let store = SecretStore::new(dir.path());
        let name = secret_name(ENVIRONMENT, "files", "env", "TOKEN");
        store.write(&name, "one").unwrap();
        store.write(&name, "two").unwrap();
        assert_eq!(store.read(&name).as_deref(), Some("two"));
    }

    #[test]
    fn removing_a_value_leaves_nothing_and_an_absent_one_reads_as_none() {
        let dir = tempfile::tempdir().unwrap();
        let store = SecretStore::new(dir.path());
        let name = secret_name(ENVIRONMENT, "files", "env", "TOKEN");
        assert_eq!(store.read(&name), None);
        store.write(&name, "one").unwrap();
        store.remove(&name);
        assert_eq!(store.read(&name), None);
        store.remove(&name);
    }

    #[test]
    fn a_store_without_a_data_directory_keeps_nothing() {
        let store = SecretStore::new(Path::new(""));
        let name = secret_name(ENVIRONMENT, "files", "env", "TOKEN");
        assert!(store.write(&name, "one").is_err());
        assert_eq!(store.read(&name), None);
    }
}
