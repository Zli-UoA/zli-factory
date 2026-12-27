use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use zli_factory_worker::fs_safe::{read_regular_file, SafeReadError};
use zli_factory_worker::{Result, WorkerError};

const MAX_CONFIG_BYTES: usize = 64 * 1024;
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Config {
    pub server_url: String,
    pub token: String,
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("server_url", &self.server_url)
            .field("token", &"[redacted]")
            .finish()
    }
}

fn non_empty(value: Option<OsString>) -> Option<OsString> {
    value.filter(|value| !value.is_empty())
}

/// 設定ファイルのパスを環境変数の値から決める。
pub fn resolve_config_path(
    env_dir: Option<OsString>,
    xdg_config_home: Option<OsString>,
    home: Option<OsString>,
) -> Result<PathBuf> {
    if let Some(dir) = non_empty(env_dir) {
        return Ok(PathBuf::from(dir).join("config.json"));
    }
    if let Some(xdg) = non_empty(xdg_config_home) {
        return Ok(PathBuf::from(xdg).join("zli-factory").join("config.json"));
    }
    if let Some(home) = non_empty(home) {
        return Ok(PathBuf::from(home)
            .join(".config")
            .join("zli-factory")
            .join("config.json"));
    }
    Err(WorkerError::config(
        "cannot determine config directory; set ZLI_FACTORY_CONFIG_DIR or HOME",
    ))
}

pub fn config_path() -> Result<PathBuf> {
    resolve_config_path(
        std::env::var_os("ZLI_FACTORY_CONFIG_DIR"),
        std::env::var_os("XDG_CONFIG_HOME"),
        std::env::var_os("HOME"),
    )
}

/// http:// または https:// で始まる URL を検証し、末尾スラッシュを除いて返す。
pub fn validate_server_url(raw: &str) -> Result<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    let rest = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
        .ok_or_else(|| WorkerError::config("server URL must start with http:// or https://"))?;
    if rest.is_empty()
        || rest.starts_with('/')
        || rest.chars().any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err(WorkerError::config("server URL is invalid"));
    }
    Ok(trimmed.to_string())
}

pub fn validate_token(token: &str) -> Result<()> {
    if token.is_empty() || !token.chars().all(|ch| ch.is_ascii_graphic()) {
        return Err(WorkerError::config("token is invalid"));
    }
    Ok(())
}

pub fn load_config() -> Result<Config> {
    let path = config_path()?;
    load_config_from(&path)
}

pub fn load_config_from(path: &Path) -> Result<Config> {
    let bytes = read_regular_file(path, MAX_CONFIG_BYTES).map_err(|err| match err {
        SafeReadError::Open(io) if io.kind() == std::io::ErrorKind::NotFound => {
            WorkerError::config("not logged in; run `zli-factory login` first")
        }
        other => WorkerError::config(format!("cannot read config: {other}")),
    })?;
    let config: Config = serde_json::from_slice(&bytes)
        .map_err(|_| WorkerError::config("config file is not valid JSON"))?;
    let server_url = validate_server_url(&config.server_url)?;
    validate_token(&config.token)?;
    Ok(Config {
        server_url,
        token: config.token,
    })
}

fn ensure_private_dir(dir: &Path) -> Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(WorkerError::config(
                    "config directory must be a directory and not a symlink",
                ));
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(dir).map_err(|err| {
                WorkerError::config(format!("cannot create config directory: {err}"))
            })?;
        }
        Err(err) => {
            return Err(WorkerError::config(format!(
                "cannot inspect config directory: {err}"
            )));
        }
    }
    #[cfg(unix)]
    {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(|err| {
            WorkerError::config(format!("cannot set config directory permissions: {err}"))
        })?;
    }
    Ok(())
}

fn temp_config_path(dir: &Path) -> PathBuf {
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    dir.join(format!(
        ".config.json.tmp-{}-{counter}-{nanos}",
        std::process::id()
    ))
}

pub fn save_config_to(path: &Path, config: &Config) -> Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| WorkerError::config("config path has no parent directory"))?;
    ensure_private_dir(dir)?;

    let mut bytes = serde_json::to_vec_pretty(config)
        .map_err(|_| WorkerError::internal("cannot encode config"))?;
    bytes.push(b'\n');

    let tmp = temp_config_path(dir);
    let write_result = (|| -> std::io::Result<()> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options.open(&tmp)?;
        file.write_all(&bytes)?;
        file.flush()?;
        Ok(())
    })();
    if let Err(err) = write_result {
        let _ = fs::remove_file(&tmp);
        return Err(WorkerError::config(format!("cannot write config: {err}")));
    }
    #[cfg(unix)]
    {
        if let Err(err) = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600)) {
            let _ = fs::remove_file(&tmp);
            return Err(WorkerError::config(format!(
                "cannot set config permissions: {err}"
            )));
        }
    }
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(WorkerError::config(format!("cannot save config: {err}")));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use zli_factory_worker::ErrorKind;

    fn temp_config() -> Config {
        Config {
            server_url: "http://127.0.0.1:8080".to_string(),
            token: "secret-token-value".to_string(),
        }
    }

    #[test]
    fn resolves_config_path_from_env_precedence() {
        let path = resolve_config_path(
            Some(OsString::from("/custom")),
            Some(OsString::from("/xdg")),
            Some(OsString::from("/home/u")),
        )
        .unwrap();
        assert_eq!(path, PathBuf::from("/custom/config.json"));

        let path = resolve_config_path(
            Some(OsString::new()),
            Some(OsString::from("/xdg")),
            Some(OsString::from("/home/u")),
        )
        .unwrap();
        assert_eq!(path, PathBuf::from("/xdg/zli-factory/config.json"));

        let path = resolve_config_path(None, None, Some(OsString::from("/home/u"))).unwrap();
        assert_eq!(
            path,
            PathBuf::from("/home/u/.config/zli-factory/config.json")
        );

        let err = resolve_config_path(None, None, None).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Config);
    }

    #[test]
    fn saves_private_config_and_roundtrips() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp
            .path()
            .join("nested")
            .join("zli-factory")
            .join("config.json");
        let config = temp_config();
        save_config_to(&path, &config).unwrap();

        #[cfg(unix)]
        {
            let dir_mode = path
                .parent()
                .unwrap()
                .metadata()
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            let file_mode = path.metadata().unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700);
            assert_eq!(file_mode, 0o600);
        }

        let loaded = load_config_from(&path).unwrap();
        assert_eq!(loaded.server_url, "http://127.0.0.1:8080");
        assert_eq!(loaded.token, "secret-token-value");

        // 上書きしてもプライベートなパーミッションを維持する
        let mut updated = config;
        updated.server_url = "https://control-plane.invalid/".to_string();
        save_config_to(&path, &updated).unwrap();
        let loaded = load_config_from(&path).unwrap();
        assert_eq!(loaded.server_url, "https://control-plane.invalid");
        #[cfg(unix)]
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn load_rejects_symlink_oversize_and_invalid_json_without_leaking_token() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("zli-factory");
        fs::create_dir(&dir).unwrap();
        let config = temp_config();
        let real = temp.path().join("real.json");
        fs::write(&real, serde_json::to_vec(&config).unwrap()).unwrap();
        let link = dir.join("config.json");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let err = load_config_from(&link).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Config);
        assert!(!err.to_string().contains(&config.token));

        let oversize = dir.join("oversize.json");
        let mut body = format!(
            "{{\"server_url\":\"http://127.0.0.1\",\"token\":\"{}\"}}",
            "a".repeat(MAX_CONFIG_BYTES)
        );
        body.push('\n');
        fs::write(&oversize, body).unwrap();
        let err = load_config_from(&oversize).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Config);
        assert!(!err.to_string().contains(&config.token));

        let invalid = dir.join("invalid.json");
        fs::write(&invalid, format!("{{\"token\":\"{}\"", config.token)).unwrap();
        let err = load_config_from(&invalid).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Config);
        assert!(!err.to_string().contains(&config.token));

        let missing = dir.join("missing.json");
        let err = load_config_from(&missing).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Config);
        assert!(err.to_string().contains("not logged in"));
    }

    #[test]
    fn rejects_symlink_config_directory_and_redacts_debug_output() {
        let temp = tempfile::tempdir().unwrap();
        let real_dir = temp.path().join("real-dir");
        fs::create_dir(&real_dir).unwrap();
        let link_dir = temp.path().join("link-dir");
        std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();
        let config = temp_config();
        let err = save_config_to(&link_dir.join("config.json"), &config).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Config);

        let debug = format!("{config:?}");
        assert!(!debug.contains(&config.token));
        assert!(debug.contains("[redacted]"));
    }

    #[test]
    fn validates_server_url_and_token() {
        assert_eq!(
            validate_server_url("http://localhost:8080/").unwrap(),
            "http://localhost:8080"
        );
        assert_eq!(
            validate_server_url("https://example.invalid/base///").unwrap(),
            "https://example.invalid/base"
        );
        assert_eq!(
            validate_server_url("ftp://example.invalid")
                .unwrap_err()
                .kind(),
            ErrorKind::Config
        );
        assert_eq!(
            validate_server_url("example.invalid").unwrap_err().kind(),
            ErrorKind::Config
        );
        assert_eq!(
            validate_server_url("http://").unwrap_err().kind(),
            ErrorKind::Config
        );
        assert!(validate_token("abc_DEF-123.456").is_ok());
        assert_eq!(validate_token("").unwrap_err().kind(), ErrorKind::Config);
        assert_eq!(
            validate_token("bad token").unwrap_err().kind(),
            ErrorKind::Config
        );
        assert_eq!(
            validate_token("bad\ntoken").unwrap_err().kind(),
            ErrorKind::Config
        );
    }
}
