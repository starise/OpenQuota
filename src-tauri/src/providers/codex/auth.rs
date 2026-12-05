use std::{
    fs,
    path::{Path, PathBuf},
};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde_json::Value;

use super::CodexError;
use crate::{hashing::sha256_hex, providers::credential_store};

/// Keyring service under which the Codex CLI stores its login.
const KEYRING_SERVICE: &str = "Codex Auth";

#[derive(Debug, Clone)]
pub struct CodexAuthState {
    source: AuthSource,
    document: Value,
    pub access_token: String,
    pub account_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AuthSource {
    File(PathBuf),
    /// CLI keyring entry, keyed by the canonical `CODEX_HOME`.
    Keyring(String),
    /// Older macOS login stored with an empty account.
    #[cfg(target_os = "macos")]
    LegacyKeychain,
}

/// The CLI `cli_auth_credentials_store` setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CredentialsStoreMode {
    File,
    Keyring,
    Auto,
    Ephemeral,
}

impl CodexAuthState {
    pub fn has_local_credentials() -> bool {
        auth_sources().iter().any(|source| {
            read_document(source).is_some_and(|document| auth_document_has_credentials(&document))
        })
    }

    pub fn load_candidates() -> Result<Vec<Self>, CodexError> {
        let mut candidates = Vec::new();
        let mut api_key_only = false;
        for source in auth_sources() {
            let Some(document) = read_document(&source) else {
                continue;
            };
            match Self::from_document(source, document) {
                Ok(state) => candidates.push(state),
                Err(document) => {
                    api_key_only |= document
                        .get("OPENAI_API_KEY")
                        .and_then(Value::as_str)
                        .is_some_and(|value| !value.is_empty());
                }
            }
        }
        if !candidates.is_empty() {
            Ok(candidates)
        } else if api_key_only {
            Err(CodexError::ApiKeyOnly)
        } else {
            Err(CodexError::NotLoggedIn)
        }
    }

    pub fn observed_account_identity() -> Option<String> {
        Self::load_candidates()
            .ok()?
            .into_iter()
            .find_map(|state| state.account_identity())
    }

    pub(super) fn account_identity(&self) -> Option<String> {
        self.account_id
            .as_deref()
            .and_then(nonempty_lowercase)
            .or_else(|| {
                self.document
                    .pointer("/tokens/id_token")
                    .and_then(Value::as_str)
                    .and_then(jwt_payload)
                    .and_then(|payload| {
                        payload
                            .pointer("/https:~1~1api.openai.com~1auth/chatgpt_account_id")
                            .or_else(|| payload.get("chatgpt_account_id"))
                            .and_then(Value::as_str)
                            .and_then(nonempty_lowercase)
                    })
            })
    }

    pub fn reload(&self) -> Result<Self, CodexError> {
        match &self.source {
            AuthSource::File(path) => load_from_path(path),
            source => {
                let document = read_document(source).ok_or(CodexError::NotLoggedIn)?;
                Self::from_document(source.clone(), document).map_err(|_| CodexError::NotLoggedIn)
            }
        }
    }

    /// Returns the document back when it has no usable access token.
    fn from_document(source: AuthSource, document: Value) -> Result<Self, Value> {
        let Some(access_token) =
            string_at(&document, "/tokens/access_token").filter(|value| !value.is_empty())
        else {
            return Err(document);
        };
        Ok(Self {
            source,
            account_id: string_at(&document, "/tokens/account_id"),
            document,
            access_token,
        })
    }
}

pub(super) fn load_from_path(path: &Path) -> Result<CodexAuthState, CodexError> {
    let text = fs::read_to_string(path).map_err(|_| CodexError::InvalidAuth)?;
    let document = parse_auth_document(&text).ok_or(CodexError::InvalidAuth)?;
    CodexAuthState::from_document(AuthSource::File(path.to_path_buf()), document)
        .map_err(|_| CodexError::NotLoggedIn)
}

fn auth_sources() -> Vec<AuthSource> {
    let codex_home = configured_codex_home().unwrap_or_else(|| home_directory().join(".codex"));
    let mode = fs::read_to_string(codex_home.join("config.toml"))
        .map(|config| credentials_store_mode(&config))
        .unwrap_or(CredentialsStoreMode::File);
    #[allow(unused_mut)]
    let mut sources = source_order(mode, auth_paths(), &keyring_account(&codex_home));
    #[cfg(target_os = "macos")]
    sources.push(AuthSource::LegacyKeychain);
    sources
}

/// Keyring and auto modes keep the login in the keyring, so it is read before any
/// `auth.json` left behind. File and ephemeral modes never consult the keyring.
fn source_order(
    mode: CredentialsStoreMode,
    files: Vec<PathBuf>,
    keyring_account: &str,
) -> Vec<AuthSource> {
    let keyring = matches!(
        mode,
        CredentialsStoreMode::Keyring | CredentialsStoreMode::Auto
    )
    .then(|| AuthSource::Keyring(keyring_account.to_owned()));
    keyring
        .into_iter()
        .chain(files.into_iter().map(AuthSource::File))
        .collect()
}

/// Reads the top-level `cli_auth_credentials_store` key; the CLI defaults to file storage.
fn credentials_store_mode(config: &str) -> CredentialsStoreMode {
    for line in config.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            break;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if key.trim() != "cli_auth_credentials_store" {
            continue;
        }
        let value = value.split('#').next().unwrap_or_default().trim();
        return match value.trim_matches(|character| character == '"' || character == '\'') {
            "keyring" => CredentialsStoreMode::Keyring,
            "auto" => CredentialsStoreMode::Auto,
            "ephemeral" => CredentialsStoreMode::Ephemeral,
            _ => CredentialsStoreMode::File,
        };
    }
    CredentialsStoreMode::File
}

/// The CLI keyring account for a `CODEX_HOME`, derived the same way as the Codex CLI.
fn keyring_account(codex_home: &Path) -> String {
    let canonical = codex_home
        .canonicalize()
        .unwrap_or_else(|_| codex_home.to_path_buf());
    store_key(&canonical.to_string_lossy())
}

fn store_key(canonical_home: &str) -> String {
    let digest = sha256_hex(canonical_home.as_bytes());
    format!("cli|{}", &digest[..16])
}

fn read_document(source: &AuthSource) -> Option<Value> {
    match source {
        AuthSource::File(path) => parse_auth_document(&fs::read_to_string(path).ok()?),
        AuthSource::Keyring(account) => parse_auth_document(&read_cli_keyring(account)?),
        #[cfg(target_os = "macos")]
        AuthSource::LegacyKeychain => {
            let bytes = credential_store::read_generic_password(KEYRING_SERVICE, "").ok()??;
            parse_auth_document(std::str::from_utf8(&bytes).ok()?)
        }
    }
}

#[cfg(target_os = "windows")]
fn read_cli_keyring(account: &str) -> Option<String> {
    let blob =
        credential_store::read_windows_credential(&windows_keyring_target(account)).ok()??;
    decode_windows_keyring_password(&blob)
}

#[cfg(not(target_os = "windows"))]
fn read_cli_keyring(account: &str) -> Option<String> {
    let bytes = credential_store::read_generic_password(KEYRING_SERVICE, account).ok()??;
    String::from_utf8(bytes).ok()
}

/// Windows Credential Manager target the CLI keyring backend uses for an account.
#[cfg(any(target_os = "windows", test))]
fn windows_keyring_target(account: &str) -> String {
    format!("{account}.{KEYRING_SERVICE}")
}

/// The CLI keyring backend stores Windows passwords as UTF-16LE.
#[cfg(any(target_os = "windows", test))]
fn decode_windows_keyring_password(blob: &[u8]) -> Option<String> {
    if !blob.len().is_multiple_of(2) {
        return None;
    }
    let units = blob
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .collect::<Vec<_>>();
    String::from_utf16(&units).ok()
}

fn home_directory() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_default()
}

fn configured_codex_home() -> Option<PathBuf> {
    crate::provider_environment::value("CODEX_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

pub fn auth_paths() -> Vec<PathBuf> {
    candidate_paths(&home_directory(), configured_codex_home().as_deref())
}

fn candidate_paths(home: &Path, codex_home: Option<&Path>) -> Vec<PathBuf> {
    if let Some(codex_home) = codex_home.filter(|path| !path.as_os_str().is_empty()) {
        return vec![codex_home.join("auth.json")];
    }
    vec![
        home.join(".config").join("codex").join("auth.json"),
        home.join(".codex").join("auth.json"),
    ]
}

fn parse_auth_document(text: &str) -> Option<Value> {
    serde_json::from_str(text).ok().or_else(|| {
        let trimmed = text.trim();
        if !trimmed.len().is_multiple_of(2) || !trimmed.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return None;
        }
        let bytes = (0..trimmed.len())
            .step_by(2)
            .map(|index| u8::from_str_radix(&trimmed[index..index + 2], 16).ok())
            .collect::<Option<Vec<_>>>()?;
        serde_json::from_slice(&bytes).ok()
    })
}

fn jwt_payload(token: &str) -> Option<Value> {
    let payload = token.split('.').nth(1)?;
    let bytes = URL_SAFE_NO_PAD.decode(payload).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn nonempty_lowercase(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_ascii_lowercase())
}

fn string_at(document: &Value, pointer: &str) -> Option<String> {
    document
        .pointer(pointer)
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn auth_document_has_credentials(document: &Value) -> bool {
    document
        .pointer("/tokens/access_token")
        .and_then(Value::as_str)
        .is_some_and(|value| !value.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
    use serde_json::json;

    use super::{
        auth_document_has_credentials, candidate_paths, credentials_store_mode,
        decode_windows_keyring_password, keyring_account, parse_auth_document, source_order,
        store_key, windows_keyring_target, AuthSource, CodexAuthState, CredentialsStoreMode,
    };

    #[test]
    fn keyring_store_key_matches_the_cli_derivation() {
        // Expected values are the first 16 hex digits of SHA-256 over the canonical path text,
        // computed independently of this code, as the Codex CLI does.
        assert_eq!(store_key("/Users/me/.codex"), "cli|01a08c84bee1350d");
        assert_eq!(store_key("/home/me/.codex-work"), "cli|3214fa274bce467c");
        assert_eq!(store_key(r"\\?\C:\Users\me\.codex"), "cli|93acf8a92121eb34");
    }

    #[test]
    fn keyring_account_uses_the_canonical_codex_home() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().join("profile");
        std::fs::create_dir(&home).unwrap();
        let canonical = home.canonicalize().unwrap();
        assert_eq!(
            keyring_account(&home.join("..").join("profile")),
            store_key(&canonical.to_string_lossy())
        );

        let missing = directory.path().join("missing");
        assert_eq!(
            keyring_account(&missing),
            store_key(&missing.to_string_lossy())
        );
    }

    #[test]
    fn credentials_store_mode_reads_the_top_level_cli_setting() {
        assert_eq!(credentials_store_mode(""), CredentialsStoreMode::File);
        assert_eq!(
            credentials_store_mode("cli_auth_credentials_store = \"keyring\"\n"),
            CredentialsStoreMode::Keyring
        );
        assert_eq!(
            credentials_store_mode("model = 'gpt'\ncli_auth_credentials_store='auto' # note\n"),
            CredentialsStoreMode::Auto
        );
        assert_eq!(
            credentials_store_mode("cli_auth_credentials_store = \"ephemeral\""),
            CredentialsStoreMode::Ephemeral
        );
        assert_eq!(
            credentials_store_mode("# cli_auth_credentials_store = \"keyring\""),
            CredentialsStoreMode::File
        );
        assert_eq!(
            credentials_store_mode("[profiles.work]\ncli_auth_credentials_store = \"keyring\""),
            CredentialsStoreMode::File
        );
        assert_eq!(
            credentials_store_mode("cli_auth_credentials_store = \"vault\""),
            CredentialsStoreMode::File
        );
    }

    #[test]
    fn keyring_modes_read_the_cli_entry_before_the_legacy_files() {
        let files = vec!["a/auth.json".into(), "b/auth.json".into()];
        let file_sources = vec![
            AuthSource::File("a/auth.json".into()),
            AuthSource::File("b/auth.json".into()),
        ];
        for mode in [CredentialsStoreMode::File, CredentialsStoreMode::Ephemeral] {
            assert_eq!(
                source_order(mode, files.clone(), "cli|0123456789abcdef"),
                file_sources
            );
        }
        for mode in [CredentialsStoreMode::Keyring, CredentialsStoreMode::Auto] {
            let mut expected = vec![AuthSource::Keyring("cli|0123456789abcdef".into())];
            expected.extend(file_sources.clone());
            assert_eq!(
                source_order(mode, files.clone(), "cli|0123456789abcdef"),
                expected
            );
        }
    }

    #[test]
    fn windows_keyring_entries_use_the_cli_target_and_utf16_blob() {
        assert_eq!(
            windows_keyring_target("cli|0123456789abcdef"),
            "cli|0123456789abcdef.Codex Auth"
        );
        let blob = r#"{"tokens":{"access_token":"placeholder"}}"#
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>();
        assert_eq!(
            decode_windows_keyring_password(&blob).as_deref(),
            Some(r#"{"tokens":{"access_token":"placeholder"}}"#)
        );
        assert_eq!(decode_windows_keyring_password(&[0x7b]), None);
    }

    #[test]
    fn codex_home_replaces_default_candidates() {
        assert_eq!(
            candidate_paths(Path::new("/users/me"), Some(Path::new("/custom/codex"))),
            vec![Path::new("/custom/codex/auth.json")]
        );
    }

    #[test]
    fn parses_hex_encoded_auth_without_exposing_tokens() {
        let raw = r#"{"tokens":{"access_token":"placeholder"}}"#;
        let hex = raw
            .bytes()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        assert_eq!(
            parse_auth_document(&hex)
                .unwrap()
                .pointer("/tokens/access_token")
                .and_then(|value| value.as_str()),
            Some("placeholder")
        );
    }

    #[test]
    fn local_detection_only_accepts_a_usable_access_token() {
        assert!(auth_document_has_credentials(
            &json!({"tokens":{"access_token":"placeholder"}})
        ));
        assert!(!auth_document_has_credentials(
            &json!({"OPENAI_API_KEY":"placeholder"})
        ));
        assert!(!auth_document_has_credentials(
            &json!({"tokens":{"refresh_token":"placeholder"}})
        ));
        assert!(!auth_document_has_credentials(
            &json!({"tokens":{"access_token":""}})
        ));
    }

    #[test]
    fn account_identity_prefers_the_explicit_id_and_falls_back_to_the_id_token() {
        let state = CodexAuthState {
            source: AuthSource::File("auth.json".into()),
            document: json!({}),
            access_token: "access".into(),
            account_id: Some("  ACCOUNT-A  ".into()),
        };
        assert_eq!(state.account_identity().as_deref(), Some("account-a"));

        let payload = URL_SAFE_NO_PAD.encode(
            serde_json::to_vec(&json!({
                "https://api.openai.com/auth": {"chatgpt_account_id": "Account-B"}
            }))
            .unwrap(),
        );
        let state = CodexAuthState {
            source: AuthSource::File("auth.json".into()),
            document: json!({"tokens": {"id_token": format!("header.{payload}.signature")}}),
            access_token: "access".into(),
            account_id: None,
        };
        assert_eq!(state.account_identity().as_deref(), Some("account-b"));
    }
}
