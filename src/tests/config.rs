//! The configuration file, paths and private files.

use crate::config::*;
use std::env;
use std::path::PathBuf;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

pub(crate) fn args(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| value.to_string()).collect()
}

#[test]
fn parse_config_accepts_single_minimal_profile() {
    let config = parse_config("[[profiles]]\nname = \"default\"\n").unwrap();
    assert_eq!(config.profiles.len(), 1);
    let profile = &config.profiles[0];
    assert_eq!(profile.name, "default");
    assert_eq!(
        profile.user_data_dir,
        "~/.config/chrome-devtools/profiles/default"
    );
}

#[test]
fn parse_config_accepts_explicit_user_data_dir() {
    let config =
        parse_config("[[profiles]]\nname = \"work\"\nuser_data_dir = \"/tmp/work\"\n").unwrap();
    assert_eq!(config.profiles[0].user_data_dir, "/tmp/work");
}

#[test]
fn parse_config_reads_wayland_display() {
    let config = parse_config(
        "[[profiles]]\nname = \"wl\"\nwayland_display = \"/run/user/1000/sellaite-chrome/wayland-0\"\n\n[[profiles]]\nname = \"plain\"\n",
    )
    .unwrap();
    assert_eq!(
        config.profiles[0].wayland_display.as_deref(),
        Some("/run/user/1000/sellaite-chrome/wayland-0")
    );
    assert_eq!(config.profiles[1].wayland_display, None);
}

#[test]
fn parse_config_rejects_unquoted_wayland_display() {
    let error = parse_config("[[profiles]]\nname = \"wl\"\nwayland_display = /tmp/wayland-1\n")
        .unwrap_err();
    assert!(error.message().starts_with("line 3: "), "{error}");
}

#[test]
fn parse_config_still_rejects_unknown_profile_keys() {
    let error = parse_config("[[profiles]]\nname = \"wl\"\ndisplay = \":1\"\n").unwrap_err();
    assert!(
        error.message().contains("line 3: unknown field `display`"),
        "{error}"
    );
}

#[test]
fn parse_config_accepts_literal_strings_and_trailing_comments() {
    let config = parse_config(
        "[[profiles]] # work\nname = 'work' # the name\nuser_data_dir = '/tmp/a\\b#c'\t# literal\n\
         wayland_display = \"/run/a#b\"# basic\n",
    )
    .unwrap();
    let profile = &config.profiles[0];
    assert_eq!(profile.name, "work");
    assert_eq!(profile.user_data_dir, "/tmp/a\\b#c");
    assert_eq!(profile.wayland_display.as_deref(), Some("/run/a#b"));
}

#[test]
fn parse_config_accepts_multiple_profiles_with_comments() {
    let toml = "
        # leading comment
        [[profiles]]
        name = \"a\"

        [[profiles]]
        name = \"b\"
    ";
    let config = parse_config(toml).unwrap();
    let names: Vec<_> = config
        .profiles
        .iter()
        .map(|profile| &profile.name)
        .collect();
    assert_eq!(names, vec!["a", "b"]);
}

#[test]
fn parse_config_rejects_empty_config() {
    assert!(parse_config("").is_err());
}

#[test]
fn parse_config_rejects_duplicate_profile_names() {
    let toml = "[[profiles]]\nname = \"a\"\n[[profiles]]\nname = \"a\"\n";
    let error = parse_config(toml).unwrap_err();
    assert!(error.message().contains("duplicate profile name"));
}

#[test]
fn parse_config_rejects_field_outside_profile_block() {
    assert!(parse_config("name = \"x\"\n").is_err());
}

#[test]
fn parse_config_rejects_unknown_key() {
    let toml = "[[profiles]]\nname = \"a\"\nweird = \"x\"\n";
    assert!(parse_config(toml).is_err());
}

#[test]
fn parse_config_rejects_unsafe_names_and_runtime_aliases() {
    for name in [
        "",
        ".",
        "..",
        "../other",
        "/absolute",
        r"other\\local",
        r"line\nbreak",
        " name",
    ] {
        let input = format!("[[profiles]]\nname = \"{name}\"\n");
        let error = parse_config(&input).unwrap_err();
        assert!(
            error.message().contains("line 2: invalid profile name"),
            "{error}"
        );
    }

    let input = "[[profiles]]\nname = \"work.v2\"\n[[profiles]]\nname = \"work_v2\"\n";
    let error = parse_config(input).unwrap_err();
    assert!(error.message().contains("same runtime filename"), "{error}");
    assert!(parse_config("[[profiles]]\nname = \"work.v2\"\n").is_ok());
}

#[test]
fn parse_config_reads_every_toml_string_form() {
    for (value, expected) in [
        (r#""line\nbreak""#, "line\nbreak"),
        (r#""a\\b \"c\" \u00e9""#, "a\\b \"c\" \u{e9}"),
        (r"'a\n\'", r"a\n\"),
        ("'say \"hi\"'", "say \"hi\""),
        ("\"it's\" # note", "it's"),
        ("\"\"\"\ntwo\nlines\"\"\"", "two\nlines"),
    ] {
        let config = parse_config(&format!(
            "[[profiles]]\nname = 'p'\nuser_data_dir = {value}\n"
        ))
        .unwrap();
        assert_eq!(config.profiles[0].user_data_dir, expected, "{value}");
    }
    let config = parse_config("profiles = [{ name = 'a' }, { name = 'b' }]\n").unwrap();
    assert_eq!(config.profiles.len(), 2);
}

#[test]
fn parse_config_names_the_line_of_malformed_values() {
    for value in [
        "foo", "", "\"", "'a\"", "\"a\\", "\"a\" b", "'a''b'", "\"\\q\"", "9222",
    ] {
        let error = parse_config(&format!(
            "[[profiles]]\nname = 'p'\nuser_data_dir = {value}\n"
        ))
        .unwrap_err();
        assert!(error.message().starts_with("line 3: "), "{value}: {error}");
        assert_eq!(error.exit_code(), 252);
    }
    let error = parse_config("[[profiles]]\nname = 'a'\n[[profiles]]\nuser_data_dir = '/tmp/b'\n")
        .unwrap_err();
    assert!(
        error.message().starts_with("line 3: missing field `name`"),
        "{error}"
    );
}

#[test]
fn home_dir_from_rejects_missing_or_empty_values_and_atomic_config_write_preserves_existing() {
    use std::ffi::OsStr;
    assert!(home_dir_from(None).is_err());
    assert!(home_dir_from(Some(OsStr::new(""))).is_err());
    assert_eq!(
        home_dir_from(Some(OsStr::new("/tmp/home"))).unwrap(),
        PathBuf::from("/tmp/home")
    );

    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = env::temp_dir().join(format!("cdt-cfg-unit-{}-{nonce}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let config_file = root.join("config.toml");
    let handles: Vec<_> = (0..4)
        .map(|_| {
            let target = config_file.clone();
            std::thread::spawn(move || {
                write_default_config_atomically(&target, &default_config_content()).unwrap();
            })
        })
        .collect();
    for handle in handles {
        handle.join().unwrap();
    }
    let written = std::fs::read_to_string(&config_file).unwrap();
    assert_eq!(written, default_config_content());
    let _ = std::fs::remove_dir_all(&root);
}

pub(crate) fn dummy_config() -> Config {
    Config {
        profiles: vec![Profile {
            name: "default".to_string(),
            user_data_dir: "/tmp/x".to_string(),
            wayland_display: None,
            disabled_tools: None,
        }],
    }
}

#[test]
fn expand_home_resolves_tilde_paths() {
    use std::ffi::OsStr;

    let fake_home = Some(OsStr::new("/tmp/fakehome"));
    assert_eq!(
        expand_home_with("~", fake_home).unwrap(),
        PathBuf::from("/tmp/fakehome")
    );
    assert_eq!(
        expand_home_with("~/foo", fake_home).unwrap(),
        PathBuf::from("/tmp/fakehome/foo")
    );
    assert_eq!(
        expand_home_with("/abs/path", fake_home).unwrap(),
        PathBuf::from("/abs/path")
    );
    assert_eq!(
        expand_home_with("/abs/path", None).unwrap(),
        PathBuf::from("/abs/path")
    );
    assert!(expand_home_with("~", None).is_err());
    assert!(expand_home_with("~/foo", Some(OsStr::new(""))).is_err());
}

#[test]
fn default_user_data_dir_for_profile_follows_prefix() {
    assert_eq!(
        default_user_data_dir_for_profile("conao3"),
        "~/.config/chrome-devtools/profiles/conao3"
    );
}

#[test]
fn find_profile_returns_named_profile_or_error() {
    let config = dummy_config();
    assert_eq!(find_profile(&config, "default").unwrap().name, "default");
    assert!(find_profile(&config, "missing").is_err());
}

#[test]
fn find_profile_error_lists_available_profiles() {
    let error = find_profile(&dummy_config(), "missing").unwrap_err();
    assert!(error.message().contains("unknown profile: missing"));
    assert!(error.message().contains("available: default"));
}

#[test]
fn parse_config_reads_disabled_tools_and_rejects_invalid_entries() {
    let config =
        parse_config("[[profiles]]\nname = \"p\"\ndisabled_tools = \"take_screenshot, perf*\"\n")
            .unwrap();
    assert_eq!(
        config.profiles[0].disabled_tools.as_deref(),
        Some("take_screenshot, perf*")
    );
    assert!(
        parse_config("[[profiles]]\nname = \"p\"\n")
            .unwrap()
            .profiles[0]
            .disabled_tools
            .is_none()
    );
    let error = parse_config("[[profiles]]\nname = \"p\"\ndisabled_tools = \"a*b\"\n").unwrap_err();
    assert!(error.message().contains("line 3"), "{error}");
}
