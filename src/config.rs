use std::env;
use std::fs;
use std::path::Path;
use std::path::PathBuf;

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

#[derive(Default)]
pub(crate) struct ProfileBuilder {
    name: Option<String>,
    user_data_dir: Option<String>,
    wayland_display: Option<String>,
    disabled_tools: Option<String>,
}

pub(crate) const CONFIG_RELATIVE_PATH: &str = ".config/chrome-devtools/config.toml";

pub(crate) const CACHE_RELATIVE_PATH: &str = ".cache/chrome-devtools";

pub(crate) const DEFAULT_PROFILE_NAME: &str = "default";

pub(crate) const DEFAULT_PROFILE_USER_DATA_DIR: &str = "~/.config/chrome-devtools/profiles/default";

pub(crate) const PROFILE_USER_DATA_DIR_PREFIX: &str = "~/.config/chrome-devtools/profiles";

pub(crate) fn load_config(create_if_missing: bool) -> Result<Config, String> {
    let path = config_path()?;
    let content = match fs::read_to_string(&path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if create_if_missing {
                create_default_config(&path)?;
            }
            default_config_content()
        }
        Err(error) => return Err(format!("failed to read {}: {error}", path.display())),
    };
    parse_config(&content).map_err(|error| format!("failed to parse {}: {error}", path.display()))
}

pub(crate) fn ensure_private_dir(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)
            .map_err(|error| format!("failed to create {}: {error}", path.display()))?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).map_err(|error| {
            format!(
                "failed to set permissions on directory {}: {error}",
                path.display()
            )
        })?;
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(path)
            .map_err(|error| format!("failed to create {}: {error}", path.display()))?;
    }
    Ok(())
}

pub(crate) fn set_private_file_permissions(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(|error| {
            format!(
                "failed to set permissions on file {}: {error}",
                path.display()
            )
        })?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

pub(crate) fn open_private_append(path: &Path) -> Result<fs::File, String> {
    let mut options = fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options
        .open(path)
        .map_err(|error| format!("failed to open {}: {error}", path.display()))?;
    set_private_file_permissions(path)?;
    Ok(file)
}

pub(crate) fn write_private_file_atomically(path: &Path, bytes: &[u8]) -> Result<(), String> {
    static TEMP_NONCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let Some(parent) = path.parent() else {
        return Err(format!("path has no parent: {}", path.display()));
    };
    ensure_private_dir(parent)?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("runtime");
    let nonce = TEMP_NONCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let temp_path = parent.join(format!(".{file_name}.tmp-{}-{nonce}", std::process::id()));
    let write_result = (|| -> Result<(), String> {
        use std::io::Write;
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&temp_path)
            .map_err(|error| format!("failed to create {}: {error}", temp_path.display()))?;
        set_private_file_permissions(&temp_path)?;
        file.write_all(bytes)
            .map_err(|error| format!("failed to write {}: {error}", temp_path.display()))?;
        fs::rename(&temp_path, path)
            .map_err(|error| format!("failed to write {}: {error}", path.display()))
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    write_result
}

pub(crate) fn create_default_config(path: &Path) -> Result<(), String> {
    let Some(parent) = path.parent() else {
        return Err(format!("config path has no parent: {}", path.display()));
    };

    ensure_private_dir(parent)?;
    let default_profile_dir = expand_home(DEFAULT_PROFILE_USER_DATA_DIR)?;
    if let Some(profiles_parent) = default_profile_dir.parent() {
        ensure_private_dir(profiles_parent)?;
    }
    ensure_private_dir(&default_profile_dir)
        .map_err(|error| format!("failed to create default profile user data dir: {error}"))?;
    write_default_config_atomically(path, &default_config_content())
}

pub(crate) fn write_default_config_atomically(path: &Path, content: &str) -> Result<(), String> {
    static TEMP_NONCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let Some(parent) = path.parent() else {
        return Err(format!("config path has no parent: {}", path.display()));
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
    write_result.map_err(|error| format!("failed to write {}: {error}", path.display()))
}

pub(crate) fn default_config_content() -> String {
    format!("[[profiles]]\nname = \"{DEFAULT_PROFILE_NAME}\"\n")
}

pub(crate) fn parse_config(content: &str) -> Result<Config, String> {
    let mut profiles = Vec::new();
    let mut current: Option<ProfileBuilder> = None;

    for (line_number, raw_line) in content.lines().enumerate() {
        let line_number = line_number + 1;
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }

        if line == "[[profiles]]" {
            push_profile(&mut profiles, current.take(), line_number)?;
            current = Some(ProfileBuilder::default());
            continue;
        }

        let Some((key, value)) = line.split_once('=') else {
            return Err(format!("line {line_number}: expected key = value"));
        };
        let Some(profile) = current.as_mut() else {
            return Err(format!(
                "line {line_number}: profile fields must be inside [[profiles]]"
            ));
        };

        let key = key.trim();
        let value = value.trim();
        match key {
            "name" => {
                let name = parse_toml_string(value, line_number)?;
                validate_profile_name(&name)
                    .map_err(|error| format!("line {line_number}: {error}"))?;
                profile.name = Some(name);
            }
            "port" => {
                eprintln!(
                    "warning: line {line_number}: 'port' is deprecated and ignored; the daemon now picks a free port automatically"
                );
            }
            "user_data_dir" => profile.user_data_dir = Some(parse_toml_string(value, line_number)?),
            "wayland_display" => {
                profile.wayland_display = Some(parse_toml_string(value, line_number)?)
            }
            "disabled_tools" => {
                let raw = parse_toml_string(value, line_number)?;
                crate::tool_filter::parse_disabled_tools(&raw)
                    .map_err(|error| format!("line {line_number}: {error}"))?;
                profile.disabled_tools = Some(raw);
            }
            unknown => {
                return Err(format!(
                    "line {line_number}: unknown profile key: {unknown}"
                ));
            }
        }
    }

    push_profile(&mut profiles, current.take(), content.lines().count() + 1)?;

    if profiles.is_empty() {
        return Err("config must define at least one [[profiles]] entry".to_string());
    }

    Ok(Config { profiles })
}

pub(crate) fn push_profile(
    profiles: &mut Vec<Profile>,
    builder: Option<ProfileBuilder>,
    line_number: usize,
) -> Result<(), String> {
    let Some(builder) = builder else {
        return Ok(());
    };

    let name = builder
        .name
        .ok_or_else(|| format!("line {line_number}: profile is missing name"))?;
    let user_data_dir = builder
        .user_data_dir
        .unwrap_or_else(|| default_user_data_dir_for_profile(&name));

    if profiles.iter().any(|profile| profile.name == name) {
        return Err(format!("duplicate profile name: {name}"));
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
        return Err(format!(
            "profile names {name:?} and {:?} use the same runtime filename {cache_key:?}",
            other.name
        ));
    }

    profiles.push(Profile {
        name,
        user_data_dir,
        wayland_display: builder.wayland_display,
        disabled_tools: builder.disabled_tools,
    });
    Ok(())
}

pub(crate) fn validate_profile_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || name.trim() != name
        || matches!(name, "." | "..")
        || name.contains(['/', '\\'])
        || name.chars().any(char::is_control)
    {
        return Err(format!(
            "invalid profile name {name:?}; use a single nonempty filename without separators, control characters, or surrounding whitespace"
        ));
    }
    Ok(())
}

pub(crate) fn default_user_data_dir_for_profile(name: &str) -> String {
    format!("{PROFILE_USER_DATA_DIR_PREFIX}/{name}")
}

pub(crate) fn parse_toml_string(value: &str, line_number: usize) -> Result<String, String> {
    let Some(inner) = value
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
    else {
        return Err(format!("line {line_number}: expected quoted string"));
    };

    let mut parsed = String::new();
    let mut chars = inner.chars();
    while let Some(character) = chars.next() {
        if character != '\\' {
            parsed.push(character);
            continue;
        }

        let Some(escaped) = chars.next() else {
            return Err(format!("line {line_number}: dangling escape in string"));
        };
        match escaped {
            '\\' => parsed.push('\\'),
            '"' => parsed.push('"'),
            'n' => parsed.push('\n'),
            'r' => parsed.push('\r'),
            't' => parsed.push('\t'),
            other => return Err(format!("line {line_number}: unsupported escape: \\{other}")),
        }
    }

    Ok(parsed)
}

pub(crate) fn home_dir_from(raw: Option<&std::ffi::OsStr>) -> Result<PathBuf, String> {
    let Some(home) = raw.filter(|value| !value.is_empty()) else {
        return Err("HOME is not set".to_string());
    };
    Ok(PathBuf::from(home))
}

pub(crate) fn home_dir() -> Result<PathBuf, String> {
    home_dir_from(env::var_os("HOME").as_deref())
}

pub(crate) fn config_path() -> Result<PathBuf, String> {
    Ok(home_dir()?.join(CONFIG_RELATIVE_PATH))
}

pub(crate) fn cache_dir() -> Result<PathBuf, String> {
    Ok(home_dir()?.join(CACHE_RELATIVE_PATH))
}

pub(crate) fn find_profile(config: &Config, name: &str) -> Result<Profile, String> {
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
            format!(
                "unknown profile: {name}; available: {available} (defined in ~/{CONFIG_RELATIVE_PATH})"
            )
        })
}

pub(crate) fn expand_home_with(
    path: &str,
    home: Option<&std::ffi::OsStr>,
) -> Result<PathBuf, String> {
    if path == "~" {
        return home_dir_from(home);
    }

    if let Some(rest) = path.strip_prefix("~/") {
        return Ok(home_dir_from(home)?.join(rest));
    }

    Ok(PathBuf::from(path))
}

pub(crate) fn expand_home(path: &str) -> Result<PathBuf, String> {
    expand_home_with(path, env::var_os("HOME").as_deref())
}
