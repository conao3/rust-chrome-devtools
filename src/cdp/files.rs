//! Checks and writes of the files that tools read and save.

use std::fs;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;

pub(super) fn reject_non_regular_output_target(path: &Path, tool: &str) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                return Err(format!(
                    "{tool} filePath must not be a symbolic link: {}",
                    path.display()
                ));
            }
            if !metadata.is_file() {
                return Err(format!(
                    "{tool} filePath must be a regular file: {}",
                    path.display()
                ));
            }
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!(
            "failed to inspect {tool} filePath {}: {error}",
            path.display()
        )),
    }
}

pub(crate) fn allowed_output_path(path: &Path, tool: &str) -> Result<PathBuf, String> {
    if !path.is_absolute() {
        return Err(format!("{tool} filePath must be absolute"));
    }
    let parent = path
        .parent()
        .ok_or_else(|| format!("{tool} filePath has no parent"))?;
    let parent = parent
        .canonicalize()
        .map_err(|error| format!("failed to resolve {tool} output parent: {error}"))?;
    let file_name = path
        .file_name()
        .ok_or_else(|| format!("{tool} filePath has no file name"))?;

    let mut roots = vec![std::env::temp_dir()];
    if let Some(home) = std::env::var_os("HOME") {
        roots.push(PathBuf::from(home));
    }
    let allowed = roots
        .into_iter()
        .filter_map(|root| root.canonicalize().ok())
        .any(|root| parent.starts_with(root));
    if !allowed {
        return Err(format!(
            "{tool} filePath must be under HOME or the OS temp directory"
        ));
    }
    let candidate = parent.join(file_name);
    reject_non_regular_output_target(&candidate, tool)?;
    Ok(candidate)
}

pub(super) fn write_output_file_atomically(
    output: &Path,
    bytes: &[u8],
    tool: &str,
) -> Result<(), String> {
    static TEMP_NONCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let parent = output
        .parent()
        .ok_or_else(|| format!("{tool} filePath has no parent"))?;
    let file_name = output
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("output");
    let nonce = TEMP_NONCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let temp_path = parent.join(format!(".{file_name}.tmp-{}-{nonce}", std::process::id()));
    let result = (|| -> Result<(), String> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
            .map_err(|error| format!("failed to create {}: {error}", temp_path.display()))?;
        file.write_all(bytes)
            .map_err(|error| format!("failed to write {}: {error}", temp_path.display()))?;
        drop(file);
        reject_non_regular_output_target(output, tool)?;
        fs::rename(&temp_path, output)
            .map_err(|error| format!("failed to write {}: {error}", output.display()))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    result
}

/// Validates a path to upload. Restricts it to the same scope as the MCP roots ($HOME and the OS
/// temp directory) and only lets existing files through.
pub(crate) fn allowed_input_path(path: &Path) -> Result<PathBuf, String> {
    if !path.is_absolute() {
        return Err(format!("file path must be absolute: {}", path.display()));
    }
    let resolved = path
        .canonicalize()
        .map_err(|error| format!("failed to resolve {}: {error}", path.display()))?;
    if !resolved.is_file() {
        return Err(format!("not a file: {}", resolved.display()));
    }
    let mut roots = vec![std::env::temp_dir()];
    if let Some(home) = std::env::var_os("HOME") {
        roots.push(PathBuf::from(home));
    }
    let allowed = roots
        .into_iter()
        .filter_map(|root| root.canonicalize().ok())
        .any(|root| resolved.starts_with(root));
    if !allowed {
        return Err(format!(
            "file path must be under HOME or the OS temp directory: {}",
            resolved.display()
        ));
    }
    Ok(resolved)
}

/// Writes `evaluate_script` output to `path` with its extension replaced by `.json`, as
/// chrome-devtools-mcp does; the path must be under HOME or the OS temp directory.
pub(crate) fn save_script_output(path: &Path, text: &str) -> Result<PathBuf, String> {
    if !path.is_absolute() {
        return Err("evaluate_script filePath must be absolute".to_string());
    }
    if path.file_name().is_none() {
        return Err("evaluate_script filePath has no file name".to_string());
    }
    let target = path.with_extension("json");
    let output = allowed_output_path(&target, "evaluate_script")?;
    write_output_file_atomically(&output, text.as_bytes(), "evaluate_script")?;
    Ok(output)
}
