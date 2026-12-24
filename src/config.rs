use crate::error::{Error, Result};
use serde::Deserialize;
use std::env;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use toml::Spanned;

#[derive(Clone, Debug)]
pub(crate) struct Config {
    pub(crate) profiles: Vec<Profile>,
}

#[derive(Clone, Debug)]
pub(crate) struct Profile {
    pub(crate) name: String,
    pub(crate) user_data_dir: String,
    pub(crate) wayland_display: Option<String>,
    /// Raw `disabled_tools` value (validated); `None` when the profile does not set it.
    pub(crate) disabled_tools: Option<String>,
}

/// The configuration file as it is written.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigFile {
    #[serde(default)]
    profiles: Vec<ProfileTable>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProfileTable {
    name: Spanned<String>,
    user_data_dir: Option<String>,
    wayland_display: Option<String>,
    disabled_tools: Option<Spanned<String>>,
}

pub(crate) const CONFIG_RELATIVE_PATH: &str = ".config/chrome-devtools/config.toml";

pub(crate) const CACHE_RELATIVE_PATH: &str = ".cache/chrome-devtools";

pub(crate) const DEFAULT_PROFILE_NAME: &str = "default";

pub(crate) const DEFAULT_PROFILE_USER_DATA_DIR: &str = "~/.config/chrome-devtools/profiles/default";

pub(crate) const PROFILE_USER_DATA_DIR_PREFIX: &str = "~/.config/chrome-devtools/profiles";

pub(crate) fn load_config(create_if_missing: bool) -> Result<Config> {
    let path = config_path()?;
    let content = match fs::read_to_string(&path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if create_if_missing {
                create_default_config(&path)?;
            }
            default_config_content()
        }
        Err(error) => {
            return Err(Error::Other(format!(
                "failed to read {}: {error}",
                path.display()
            )));
        }
    };
    parse_config(&content)
        .map_err(|error| Error::Parameter(format!("failed to parse {}: {error}", path.display())))
}

pub(crate) fn ensure_private_dir(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)
            .map_err(|error| {
                Error::Other(format!("failed to create {}: {error}", path.display()))
            })?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).map_err(|error| {
            Error::Other(format!(
                "failed to set permissions on directory {}: {error}",
                path.display()
            ))
        })?;
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(path).map_err(|error| {
            Error::Other(format!("failed to create {}: {error}", path.display()))
        })?;
    }
    Ok(())
}

pub(crate) fn set_private_file_permissions(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(|error| {
            Error::Other(format!(
                "failed to set permissions on file {}: {error}",
                path.display()
            ))
        })?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

pub(crate) fn open_private_append(path: &Path) -> Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options
        .open(path)
        .map_err(|error| Error::Other(format!("failed to open {}: {error}", path.display())))?;
    set_private_file_permissions(path)?;
    Ok(file)
}

pub(crate) fn write_private_file_atomically(path: &Path, bytes: &[u8]) -> Result<()> {
    static TEMP_NONCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let Some(parent) = path.parent() else {
        return Err(Error::Other(format!(
            "path has no parent: {}",
            path.display()
        )));
    };
    ensure_private_dir(parent)?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("runtime");
    let nonce = TEMP_NONCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let temp_path = parent.join(format!(".{file_name}.tmp-{}-{nonce}", std::process::id()));
    let write_result = (|| -> Result<()> {
        use std::io::Write;
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temp_path).map_err(|error| {
            Error::Other(format!("failed to create {}: {error}", temp_path.display()))
        })?;
        set_private_file_permissions(&temp_path)?;
        file.write_all(bytes).map_err(|error| {
            Error::Other(format!("failed to write {}: {error}", temp_path.display()))
        })?;
        fs::rename(&temp_path, path)
            .map_err(|error| Error::Other(format!("failed to write {}: {error}", path.display())))
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    write_result
}

pub(crate) fn create_default_config(path: &Path) -> Result<()> {
    let Some(parent) = path.parent() else {
        return Err(Error::Other(format!(
            "config path has no parent: {}",
            path.display()
        )));
    };

    ensure_private_dir(parent)?;
    let default_profile_dir = expand_home(DEFAULT_PROFILE_USER_DATA_DIR)?;
    if let Some(profiles_parent) = default_profile_dir.parent() {
        ensure_private_dir(profiles_parent)?;
    }
    ensure_private_dir(&default_profile_dir).map_err(|error| {
        Error::Other(format!(
            "failed to create default profile user data dir: {error}"
        ))
    })?;
    write_default_config_atomically(path, &default_config_content())
}

pub(crate) fn write_default_config_atomically(path: &Path, content: &str) -> Result<()> {
    static TEMP_NONCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let Some(parent) = path.parent() else {
        return Err(Error::Other(format!(
            "config path has no parent: {}",
            path.display()
        )));
    };
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("config.toml");
    let nonce = TEMP_NONCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let temp_path = parent.join(format!(".{file_name}.tmp-{}-{nonce}", std::process::id()));
    let write_result = (|| -> std::io::Result<()> {
        use std::io::Write;
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temp_path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&temp_path, fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        drop(file);
        match fs::hard_link(&temp_path, path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
            Err(_) => {
                if !path.exists() {
                    fs::rename(&temp_path, path)?;
                }
                Ok(())
            }
        }
    })();
    let _ = fs::remove_file(&temp_path);
    write_result
        .map_err(|error| Error::Other(format!("failed to write {}: {error}", path.display())))
}

pub(crate) fn default_config_content() -> String {
    format!("[[profiles]]\nname = \"{DEFAULT_PROFILE_NAME}\"\n")
}

pub(crate) fn parse_config(content: &str) -> Result<Config> {
    let error_at = |offset: usize, message: &str| {
        let before = &content.as_bytes()[..offset.min(content.len())];
        let line = before.iter().filter(|byte| **byte == b'\n').count() + 1;
        Error::Parameter(format!("line {line}: {message}"))
    };
    let file: ConfigFile = toml::from_str(content).map_err(|error| {
        let offset = error.span().map_or(0, |span| span.start);
        error_at(offset, error.message())
    })?;

    let mut profiles = Vec::new();
    for table in file.profiles {
        validate_profile_name(table.name.get_ref())
            .map_err(|error| error_at(table.name.span().start, error.message()))?;
        if let Some(raw) = &table.disabled_tools {
            crate::tool_filter::parse_disabled_tools(raw.get_ref())
                .map_err(|error| error_at(raw.span().start, &error))?;
        }
        push_profile(&mut profiles, table)?;
    }

    if profiles.is_empty() {
        return Err(Error::Parameter(
            "config must define at least one [[profiles]] entry".to_string(),
        ));
    }

    Ok(Config { profiles })
}

fn push_profile(profiles: &mut Vec<Profile>, table: ProfileTable) -> Result<()> {
    let name = table.name.into_inner();
    let user_data_dir = table
        .user_data_dir
        .unwrap_or_else(|| default_user_data_dir_for_profile(&name));

    if profiles.iter().any(|profile| profile.name == name) {
        return Err(Error::Parameter(format!("duplicate profile name: {name}")));
    }

    let cache_key = crate::lock::safe_lock_name(&name);
    if let Some(other) = profiles.iter().find(|profile| {
        let other_key = crate::lock::safe_lock_name(&profile.name);
        if cfg!(target_os = "macos") {
            other_key.eq_ignore_ascii_case(&cache_key)
        } else {
            other_key == cache_key
        }
    }) {
        return Err(Error::Parameter(format!(
            "profile names {name:?} and {:?} use the same runtime filename {cache_key:?}",
            other.name
        )));
    }

    profiles.push(Profile {
        name,
        user_data_dir,
        wayland_display: table.wayland_display,
        disabled_tools: table.disabled_tools.map(Spanned::into_inner),
    });
    Ok(())
}

pub(crate) fn validate_profile_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.trim() != name
        || matches!(name, "." | "..")
        || name.contains(['/', '\\'])
        || name.chars().any(char::is_control)
    {
        return Err(Error::Parameter(format!(
            "invalid profile name {name:?}; use a single nonempty filename without separators, control characters, or surrounding whitespace"
        )));
    }
    Ok(())
}

pub(crate) fn default_user_data_dir_for_profile(name: &str) -> String {
    format!("{PROFILE_USER_DATA_DIR_PREFIX}/{name}")
}

pub(crate) fn home_dir_from(raw: Option<&std::ffi::OsStr>) -> Result<PathBuf> {
    let Some(home) = raw.filter(|value| !value.is_empty()) else {
        return Err(Error::Parameter("HOME is not set".to_string()));
    };
    Ok(PathBuf::from(home))
}

pub(crate) fn home_dir() -> Result<PathBuf> {
    home_dir_from(env::var_os("HOME").as_deref())
}

pub(crate) fn config_path() -> Result<PathBuf> {
    Ok(home_dir()?.join(CONFIG_RELATIVE_PATH))
}

pub(crate) fn cache_dir() -> Result<PathBuf> {
    Ok(home_dir()?.join(CACHE_RELATIVE_PATH))
}

pub(crate) fn find_profile(config: &Config, name: &str) -> Result<Profile> {
    config
        .profiles
        .iter()
        .find(|profile| profile.name == name)
        .cloned()
        .ok_or_else(|| {
            let available = config
                .profiles
                .iter()
                .map(|profile| profile.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            Error::Target(format!(
                "unknown profile: {name}; available: {available} (defined in ~/{CONFIG_RELATIVE_PATH})"
            ))
        })
}

pub(crate) fn expand_home_with(path: &str, home: Option<&std::ffi::OsStr>) -> Result<PathBuf> {
    if path == "~" {
        return home_dir_from(home);
    }

    if let Some(rest) = path.strip_prefix("~/") {
        return Ok(home_dir_from(home)?.join(rest));
    }

    Ok(PathBuf::from(path))
}

pub(crate) fn expand_home(path: &str) -> Result<PathBuf> {
    expand_home_with(path, env::var_os("HOME").as_deref())
}
