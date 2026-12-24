use std::{ffi::OsString, fs};

use clap::{Arg, Command, ValueHint, builder::ValueRange};

use crate::error::{Result, parameter};

pub fn pascal_case(kebab: &str) -> String {
    kebab
        .split('-')
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().chain(chars).collect(),
                None => String::new(),
            }
        })
        .collect()
}

/// Reads a `file://` path; standard input is read from the inherited descriptor, because
/// reopening `/dev/stdin` fails with `Permission denied` when stdin is a pipe owned by sshd.
fn read_paramfile(path: &str) -> std::io::Result<String> {
    if matches!(path, "/dev/stdin" | "/dev/fd/0" | "/proc/self/fd/0") {
        let mut content = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut content)?;
        return Ok(content);
    }
    fs::read_to_string(path)
}

/// The content of the file that a `file://` value names; any other value as it is.
fn expand_file_value(value: &str) -> Result<String> {
    let Some(path) = value.strip_prefix("file://") else {
        return Ok(value.to_string());
    };
    read_paramfile(path).map_err(|error| {
        parameter(format!(
            "Error parsing parameter: Unable to load paramfile {value}: {error}"
        ))
    })
}

/// A URL parameter keeps a `file://` value, which is a URL Chrome can open.
fn expands_file_values(arg: &Arg) -> bool {
    arg.get_action().takes_values() && arg.get_value_hint() != ValueHint::Url
}

fn find_long<'a>(command: &'a Command, name: &str) -> Option<&'a Arg> {
    command
        .get_arguments()
        .find(|arg| arg.get_long() == Some(name))
}

fn value_range(arg: &Arg) -> ValueRange {
    arg.get_num_args().unwrap_or_else(|| {
        if arg.get_action().takes_values() {
            ValueRange::SINGLE
        } else {
            ValueRange::EMPTY
        }
    })
}

/// Expands the `file://` values of named parameters and rewrites a trailing `help` on an operation
/// into `--help`. Everything after `--` stays as it is.
pub fn prepare(root: &Command, raw: Vec<OsString>) -> Result<Vec<String>> {
    let mut argv = raw
        .into_iter()
        .map(|token| {
            token
                .into_string()
                .map_err(|token| parameter(format!("argument is not UTF-8: {token:?}")))
        })
        .collect::<Result<Vec<_>>>()?;

    let mut command = root;
    let mut path = Vec::new();
    let mut index = 1;
    while index < argv.len() {
        let token = argv[index].clone();
        if token == "--" {
            break;
        }
        if let Some(parameter) = token.strip_prefix("--") {
            if let Some((name, value)) = parameter.split_once('=') {
                if find_long(command, name).is_some_and(expands_file_values) {
                    argv[index] = format!("--{name}={}", expand_file_value(value)?);
                }
            } else if let Some(arg) = find_long(command, parameter) {
                let range = value_range(arg);
                let mut taken = 0;
                while range.takes_values()
                    && index + 1 < argv.len()
                    && taken < range.max_values()
                    && !argv[index + 1].starts_with("--")
                    && (range.min_values() > 0
                        || arg
                            .get_possible_values()
                            .iter()
                            .any(|value| value.matches(&argv[index + 1], false)))
                {
                    index += 1;
                    taken += 1;
                    if expands_file_values(arg) {
                        argv[index] = expand_file_value(&argv[index])?;
                    }
                }
            }
        } else if !token.starts_with('-') {
            if let Some(subcommand) = command.find_subcommand(&token) {
                command = subcommand;
                path.push(token);
            } else if token == "help" && !command.has_subcommands() && !path.is_empty() {
                argv[index] = "--help".to_string();
            }
        }
        index += 1;
    }
    Ok(argv)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pascal_case_joins_kebab_words() {
        assert_eq!(pascal_case("manifest-file"), "ManifestFile");
        assert_eq!(pascal_case("cc"), "Cc");
    }

    fn command() -> Command {
        let mut root = Command::new("cli").subcommand(
            Command::new("open")
                .arg(Arg::new("url").long("url").value_hint(ValueHint::Url))
                .arg(Arg::new("name").long("name"))
                .arg(Arg::new("steps").long("steps").num_args(1..))
                .arg(Arg::new("rest").num_args(0..)),
        );
        root.build();
        root
    }

    fn prepared(args: &[&str]) -> Result<Vec<String>> {
        let raw = ["cli", "open"].iter().chain(args).map(OsString::from);
        prepare(&command(), raw.collect()).map(|argv| argv[2..].to_vec())
    }

    #[test]
    fn prepare_expands_file_values_of_named_parameters_only() {
        let path = std::env::temp_dir().join(format!("cdt-paramfile-{}", std::process::id()));
        fs::write(&path, "content").unwrap();
        let file = format!("file://{}", path.display());
        let joined = |name: &str, value: &str| format!("--{name}={value}");

        assert_eq!(prepared(&["--name", &file]).unwrap(), ["--name", "content"]);
        assert_eq!(
            prepared(&[&joined("name", &file)]).unwrap(),
            ["--name=content"]
        );
        assert_eq!(
            prepared(&["--steps", "a", &file, &file]).unwrap(),
            ["--steps", "a", "content", "content"]
        );
        assert_eq!(prepared(&["--url", &file]).unwrap(), ["--url", &file]);
        assert_eq!(
            prepared(&[&joined("url", &file)]).unwrap(),
            [joined("url", &file)]
        );
        assert_eq!(
            prepared(&["--", "--name", &file, &joined("name", &file)]).unwrap(),
            ["--", "--name", &file, &joined("name", &file)]
        );
        fs::remove_file(&path).unwrap();
        assert!(matches!(
            prepared(&["--name", &file]),
            Err(crate::error::Error::Parameter(_))
        ));
        assert!(prepared(&["--url", &file]).is_ok());
    }
}
