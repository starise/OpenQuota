use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
};

use rusqlite::OptionalExtension;
use serde_json::Value;
use zeroize::{Zeroize, Zeroizing};

use super::{database::open_read_only, OpenCodeError};

const MAX_AUTH_FILE_BYTES: u64 = 1024 * 1024;
const DEFAULT_DATABASE: &str = "opencode.db";
const LEGACY_CREDENTIAL_MIGRATION: &str = "20260805200742_import_legacy_credentials";

#[derive(Debug, Clone)]
pub(crate) struct OpenCodePaths {
    data_directory: PathBuf,
    database: Option<PathBuf>,
}

impl OpenCodePaths {
    pub(crate) fn new() -> Self {
        Self::from_environment(|name| std::env::var(name).ok(), &home_directory())
    }

    fn from_environment(
        environment: impl Fn(&str) -> Option<String>,
        home_directory: &Path,
    ) -> Self {
        let data_directory = data_directory(&environment, home_directory);
        Self {
            database: active_database(&data_directory, environment("OPENCODE_DB")),
            data_directory,
        }
    }

    #[cfg(test)]
    pub(crate) fn for_data_directory(data_directory: PathBuf) -> Self {
        Self {
            database: active_database(&data_directory, None),
            data_directory,
        }
    }

    #[cfg(test)]
    fn database_path(&self) -> Option<PathBuf> {
        self.database.clone()
    }

    /// The database OpenCode itself opens, so at most one file.
    pub(crate) fn database_files(&self) -> Result<Vec<PathBuf>, OpenCodeError> {
        let Some(path) = &self.database else {
            return Ok(Vec::new());
        };
        match fs::metadata(path) {
            Ok(_) => Ok(vec![path.clone()]),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let parent_is_file = path
                    .parent()
                    .and_then(|parent| fs::metadata(parent).ok())
                    .is_some_and(|metadata| !metadata.is_dir());
                if parent_is_file {
                    Err(OpenCodeError::DataDirectoryUnreadable)
                } else {
                    Ok(Vec::new())
                }
            }
            Err(_) => Err(OpenCodeError::DataDirectoryUnreadable),
        }
    }

    pub(crate) fn go_api_key(&self) -> Result<Option<Zeroizing<String>>, OpenCodeError> {
        let mut imported = false;
        for path in self.database_files()? {
            let Ok(mut database) = open_read_only(&path) else {
                continue;
            };
            let Ok(transaction) = database.transaction() else {
                continue;
            };
            let migrated = transaction.query_row(
                "SELECT EXISTS (SELECT 1 FROM migration WHERE id = ?1)",
                [LEGACY_CREDENTIAL_MIGRATION],
                |row| row.get::<_, bool>(0),
            );
            if !matches!(migrated, Ok(true)) {
                continue;
            }
            imported = true;
            let key = transaction
                .query_row(
                    "SELECT trim(json_extract(value, '$.key')) FROM credential
                     WHERE integration_id = 'opencode-go' AND (active IS NULL OR active = 1)
                       AND json_extract(value, '$.type') = 'key'
                       AND json_type(value, '$.key') = 'text'
                       AND trim(json_extract(value, '$.key')) <> ''
                     ORDER BY active DESC, time_updated DESC, id DESC LIMIT 1",
                    [],
                    |row| row.get::<_, String>(0).map(Zeroizing::new),
                )
                .optional()
                .map_err(|_| OpenCodeError::CredentialsUnreadable)?;
            if key.is_some() {
                return Ok(key);
            }
        }
        if imported {
            return Ok(None);
        }
        self.legacy_go_api_key()
    }

    fn legacy_go_api_key(&self) -> Result<Option<Zeroizing<String>>, OpenCodeError> {
        let path = self.data_directory.join("auth.json");
        let file = match fs::File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(OpenCodeError::CredentialsUnreadable),
        };
        let metadata = file
            .metadata()
            .map_err(|_| OpenCodeError::CredentialsUnreadable)?;
        if !metadata.is_file() || metadata.len() > MAX_AUTH_FILE_BYTES {
            return Err(OpenCodeError::CredentialsUnreadable);
        }
        let mut content = Zeroizing::new(String::with_capacity(metadata.len() as usize));
        file.take(MAX_AUTH_FILE_BYTES + 1)
            .read_to_string(&mut content)
            .map_err(|_| OpenCodeError::CredentialsUnreadable)?;
        if content.len() as u64 > MAX_AUTH_FILE_BYTES {
            return Err(OpenCodeError::CredentialsUnreadable);
        }
        let mut value = serde_json::from_str::<Value>(&content)
            .map_err(|_| OpenCodeError::CredentialsUnreadable)?;
        let credentials = value
            .as_object_mut()
            .ok_or(OpenCodeError::CredentialsUnreadable)?;
        let Some(key_value) = credentials
            .get_mut("opencode-go")
            .and_then(Value::as_object_mut)
            .and_then(|entry| entry.get_mut("key"))
        else {
            return Ok(None);
        };
        let key = key_value
            .as_str()
            .map(str::trim)
            .filter(|key| !key.is_empty())
            .map(|key| Zeroizing::new(key.to_owned()));
        if let Value::String(value) = key_value {
            value.zeroize();
        }
        Ok(key)
    }
}

fn data_directory(environment: impl Fn(&str) -> Option<String>, home_directory: &Path) -> PathBuf {
    if let Some(configured) = environment("OPENCODE_DATA_DIR").and_then(non_empty) {
        return expand_home(&configured, home_directory);
    }
    if let Some(xdg_data_home) = environment("XDG_DATA_HOME").and_then(non_empty) {
        return expand_home(&xdg_data_home, home_directory).join("opencode");
    }
    home_directory.join(".local").join("share").join("opencode")
}

/// Mirrors the CLI's `databasePath`: `OPENCODE_DB`, absolute or relative to the data
/// directory, wins. Otherwise every release channel uses `opencode.db`. `:memory:` has no file.
fn active_database(data_directory: &Path, configured: Option<String>) -> Option<PathBuf> {
    match configured.and_then(non_empty) {
        Some(name) if name == ":memory:" => None,
        Some(name) => Some(data_directory.join(name)),
        None => Some(data_directory.join(DEFAULT_DATABASE)),
    }
}

fn home_directory() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_default()
}

fn expand_home(value: &str, home_directory: &Path) -> PathBuf {
    if value == "~" {
        return home_directory.to_path_buf();
    }
    if let Some(relative) = value
        .strip_prefix("~/")
        .or_else(|| value.strip_prefix("~\\"))
    {
        return home_directory.join(relative);
    }
    PathBuf::from(value)
}

fn non_empty(value: String) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, fs, path::Path};

    use rusqlite::Connection;
    use tempfile::tempdir;

    use super::{data_directory, OpenCodePaths, MAX_AUTH_FILE_BYTES};
    use crate::providers::opencode::OpenCodeError;

    fn create_migrated_database(path: &Path) -> Connection {
        let connection = Connection::open(path).unwrap();
        connection
            .execute(
                "CREATE TABLE migration (id TEXT PRIMARY KEY, time_completed INTEGER NOT NULL)",
                [],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO migration VALUES ('20260805200742_import_legacy_credentials', 1)",
                [],
            )
            .unwrap();
        connection
            .execute(
                "CREATE TABLE credential (
                    id TEXT PRIMARY KEY,
                    integration_id TEXT,
                    label TEXT NOT NULL,
                    value TEXT NOT NULL,
                    connector_id TEXT,
                    method_id TEXT,
                    active INTEGER,
                    time_created INTEGER NOT NULL,
                    time_updated INTEGER NOT NULL
                )",
                [],
            )
            .unwrap();
        connection
    }

    fn write_legacy_auth(directory: &Path, key: &str) {
        fs::write(
            directory.join("auth.json"),
            serde_json::json!({"opencode-go": {"type": "api", "key": key}}).to_string(),
        )
        .unwrap();
    }

    #[test]
    fn data_directory_precedence_and_home_expansion_are_cross_platform() {
        let home = std::path::Path::new("/users/me");
        let environment = HashMap::from([
            ("OPENCODE_DATA_DIR", " ~/custom/opencode "),
            ("XDG_DATA_HOME", "/xdg/data"),
        ]);
        assert_eq!(
            data_directory(|name| environment.get(name).map(ToString::to_string), home),
            home.join("custom/opencode")
        );

        let xdg = HashMap::from([("XDG_DATA_HOME", "~/xdg")]);
        assert_eq!(
            data_directory(|name| xdg.get(name).map(ToString::to_string), home),
            home.join("xdg/opencode")
        );
        assert_eq!(
            data_directory(|_| None, home),
            home.join(".local/share/opencode")
        );
    }

    #[test]
    fn active_database_follows_opencode_db_like_the_cli() {
        let home = Path::new("/users/me");
        let paths = |db: Option<&str>| {
            let environment = HashMap::from([
                ("OPENCODE_DATA_DIR", "/data/opencode"),
                ("OPENCODE_DB", db.unwrap_or("")),
            ]);
            OpenCodePaths::from_environment(
                |name| {
                    environment
                        .get(name)
                        .filter(|value| !value.is_empty())
                        .map(ToString::to_string)
                },
                home,
            )
        };
        let directory = Path::new("/data/opencode");
        assert_eq!(
            paths(None).database_path(),
            Some(directory.join("opencode.db"))
        );
        assert_eq!(
            paths(Some("work.db")).database_path(),
            Some(directory.join("work.db"))
        );
        assert_eq!(
            paths(Some("sub/work.db")).database_path(),
            Some(directory.join("sub/work.db"))
        );
        let absolute = std::env::temp_dir().join("elsewhere.db");
        assert_eq!(
            paths(Some(absolute.to_str().unwrap())).database_path(),
            Some(absolute)
        );
        assert_eq!(paths(Some(":memory:")).database_path(), None);
    }

    #[test]
    fn only_the_active_database_is_listed_never_other_channels() {
        let directory = tempdir().unwrap();
        for name in ["opencode-next.db", "opencode.db", "other.db"] {
            fs::write(directory.path().join(name), "").unwrap();
        }

        let paths = OpenCodePaths::for_data_directory(directory.path().to_path_buf());
        assert_eq!(
            paths.database_files().unwrap(),
            [directory.path().join("opencode.db")]
        );
    }

    #[test]
    fn credential_is_never_taken_from_another_channel_database() {
        let directory = tempdir().unwrap();
        let other = create_migrated_database(&directory.path().join("opencode-next.db"));
        other.execute_batch(
            r#"INSERT INTO credential (id, integration_id, label, value, active, time_created, time_updated)
               VALUES ('k', 'opencode-go', 'API key', '{"type":"key","key":"next-channel-key"}', 1, 1, 1);"#,
        ).unwrap();
        drop(other);
        drop(create_migrated_database(
            &directory.path().join("opencode.db"),
        ));

        let paths = OpenCodePaths::for_data_directory(directory.path().to_path_buf());

        assert!(paths.go_api_key().unwrap().is_none());
    }

    #[test]
    fn opencode_db_selects_both_the_credential_and_the_history_source() {
        let directory = tempdir().unwrap();
        let default = create_migrated_database(&directory.path().join("opencode.db"));
        default.execute_batch(
            r#"INSERT INTO credential (id, integration_id, label, value, active, time_created, time_updated)
               VALUES ('k', 'opencode-go', 'API key', '{"type":"key","key":"default-key"}', 1, 1, 1);"#,
        ).unwrap();
        drop(default);
        let custom = create_migrated_database(&directory.path().join("custom.db"));
        custom.execute_batch(
            r#"INSERT INTO credential (id, integration_id, label, value, active, time_created, time_updated)
               VALUES ('k', 'opencode-go', 'API key', '{"type":"key","key":"custom-key"}', 1, 1, 1);"#,
        ).unwrap();
        drop(custom);

        let data = directory.path().to_string_lossy().into_owned();
        let environment = HashMap::from([
            ("OPENCODE_DATA_DIR", data.as_str()),
            ("OPENCODE_DB", "custom.db"),
        ]);
        let paths = OpenCodePaths::from_environment(
            |name| environment.get(name).map(ToString::to_string),
            Path::new(""),
        );

        assert_eq!(
            paths.database_files().unwrap(),
            [directory.path().join("custom.db")]
        );
        assert_eq!(paths.go_api_key().unwrap().unwrap().as_str(), "custom-key");
    }

    #[test]
    fn missing_directory_is_absence_but_unreadable_path_is_typed() {
        let directory = tempdir().unwrap();
        assert!(
            OpenCodePaths::for_data_directory(directory.path().join("missing"))
                .database_files()
                .unwrap()
                .is_empty()
        );

        let file = directory.path().join("not-a-directory");
        fs::write(&file, "").unwrap();
        assert_eq!(
            OpenCodePaths::for_data_directory(file)
                .database_files()
                .unwrap_err(),
            OpenCodeError::DataDirectoryUnreadable
        );
    }

    #[test]
    fn go_key_loader_tolerates_unrelated_entries_and_rejects_bad_storage() {
        let directory = tempdir().unwrap();
        let paths = OpenCodePaths::for_data_directory(directory.path().to_path_buf());
        assert_eq!(paths.go_api_key().unwrap(), None);

        fs::write(
            directory.path().join("auth.json"),
            r#"{"$schema":"v1","other":[],"opencode-go":{"type":"api","key":"  key-1  "}}"#,
        )
        .unwrap();
        let key = paths.go_api_key().unwrap().unwrap();
        assert_eq!(key.as_str(), "key-1");

        fs::write(directory.path().join("auth.json"), "not json").unwrap();
        assert_eq!(
            paths.go_api_key().unwrap_err(),
            OpenCodeError::CredentialsUnreadable
        );

        fs::write(directory.path().join("auth.json"), "[]").unwrap();
        assert_eq!(
            paths.go_api_key().unwrap_err(),
            OpenCodeError::CredentialsUnreadable
        );

        fs::write(
            directory.path().join("auth.json"),
            vec![b' '; MAX_AUTH_FILE_BYTES as usize + 1],
        )
        .unwrap();
        assert_eq!(
            paths.go_api_key().unwrap_err(),
            OpenCodeError::CredentialsUnreadable
        );
    }

    #[test]
    fn migrated_database_key_overrides_legacy_file_and_selects_active_newest_key() {
        let directory = tempdir().unwrap();
        write_legacy_auth(directory.path(), "stale-v1-key");
        let connection = create_migrated_database(&directory.path().join("opencode.db"));
        connection.execute_batch(r#"
            INSERT INTO credential (id, integration_id, label, value, active, time_created, time_updated) VALUES
              ('inactive', 'opencode-go', 'API key', '{"type":"key","key":"inactive-key"}', 0, 1, 100),
              ('legacy', 'opencode-go', 'API key', '{"type":"key","key":"null-active-key"}', NULL, 1, 300),
              ('old', 'opencode-go', 'API key', '{"type":"key","key":"old-active-key"}', 1, 1, 10),
              ('new', 'opencode-go', 'API key', '{"type":"key","key":"current-key"}', 1, 1, 20);
        "#).unwrap();
        drop(connection);

        let paths = OpenCodePaths::for_data_directory(directory.path().to_path_buf());

        assert_eq!(paths.go_api_key().unwrap().unwrap().as_str(), "current-key");
    }

    #[test]
    fn completed_credential_migration_prevents_legacy_key_revival_when_no_key_exists() {
        let directory = tempdir().unwrap();
        write_legacy_auth(directory.path(), "stale-v1-key");
        drop(create_migrated_database(
            &directory.path().join("opencode.db"),
        ));

        let paths = OpenCodePaths::for_data_directory(directory.path().to_path_buf());

        assert!(paths.go_api_key().unwrap().is_none());
    }

    #[test]
    fn pre_migration_database_keeps_legacy_auth_fallback() {
        let directory = tempdir().unwrap();
        write_legacy_auth(directory.path(), "legacy-key");
        let connection = create_migrated_database(&directory.path().join("opencode.db"));
        connection.execute("DELETE FROM migration", []).unwrap();
        drop(connection);

        let paths = OpenCodePaths::for_data_directory(directory.path().to_path_buf());

        assert_eq!(paths.go_api_key().unwrap().unwrap().as_str(), "legacy-key");
    }

    #[test]
    fn unreadable_database_does_not_hide_legacy_auth_and_migrated_schema_errors_are_typed() {
        let directory = tempdir().unwrap();
        write_legacy_auth(directory.path(), "legacy-key");
        fs::write(directory.path().join("opencode.db"), b"not sqlite").unwrap();
        let paths = OpenCodePaths::for_data_directory(directory.path().to_path_buf());
        assert_eq!(paths.go_api_key().unwrap().unwrap().as_str(), "legacy-key");

        fs::remove_file(directory.path().join("opencode.db")).unwrap();
        let connection = create_migrated_database(&directory.path().join("opencode.db"));
        connection.execute("DROP TABLE credential", []).unwrap();
        drop(connection);

        assert_eq!(
            paths.go_api_key().unwrap_err(),
            OpenCodeError::CredentialsUnreadable
        );
    }
}
