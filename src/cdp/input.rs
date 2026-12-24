//! Clicks, keys, text and file inputs.

use super::*;
use crate::frame;
use serde_json::Value;
use std::path::Path;

pub(super) fn dispatch_click(client: &mut CdpClient, x: f64, y: f64) -> Result<(), String> {
    for event_type in ["mousePressed", "mouseReleased"] {
        client.call(serde_json::json!({
            "method": "Input.dispatchMouseEvent",
            "params": {
                "type": event_type,
                "x": x,
                "y": y,
                "button": "left",
                "clickCount": 1
            }
        }))?;
    }
    Ok(())
}

pub(crate) fn click_at(port: u16, target_id: &str, x: f64, y: f64) -> Result<(), String> {
    let mut client = connect_page_client(port, target_id)?;
    dispatch_click(&mut client, x, y)
}

pub(crate) fn click_selector(
    port: u16,
    target_id: &str,
    selector: &str,
) -> Result<(f64, f64), String> {
    let mut client = connect_page_client(port, target_id)?;
    let located = frame::locate(&mut client, selector)?;
    let point = frame::click_point(&mut client, &located);
    located.release(&mut client);
    let (x, y) = point?;
    dispatch_click(&mut client, x, y)?;
    Ok((x, y))
}

/// The visible clickable elements of the top frame, in document order.
/// One collection serves both click_text and list_clickables, so the
/// 1-based numbers list_clickables prints are the indexes click_text
/// resolves against. Resolving at call time keeps clicks independent of
/// snapshot uids, which change on every snapshot.
pub(super) const CLICKABLES_FN: &str = r#"() => {
  const els = [];
  const seen = new Set();
  for (const el of document.querySelectorAll('a, button, input, select, textarea, summary, [role="button"], [role="link"], [role="menuitem"], [role="tab"], [role="checkbox"], [role="radio"], [onclick]')) {
    if (seen.has(el)) continue;
    seen.add(el);
    const style = getComputedStyle(el);
    const rect = el.getBoundingClientRect();
    if (style.display === 'none' || style.visibility === 'hidden' || rect.width === 0 || rect.height === 0) continue;
    els.push(el);
  }
  return els;
}"#;

pub(super) const CLICKABLE_DESCRIBE_JS: &str = r#"el => {
  let label = (el.innerText || '').trim().replace(/\s+/g, ' ');
  if (!label) label = (el.getAttribute('aria-label') || '').trim();
  if (!label && (el.tagName === 'INPUT' || el.tagName === 'TEXTAREA')) label = el.value || el.placeholder || '';
  if (!label) label = (el.getAttribute('title') || '').trim();
  return {
    tag: el.tagName.toLowerCase(),
    type: el.getAttribute('type') || '',
    label: label.slice(0, 80),
    href: el.tagName === 'A' ? (el.getAttribute('href') || '') : '',
    disabled: !!el.disabled,
  };
}"#;

pub(super) fn collect_clickables(client: &mut CdpClient) -> Result<Vec<Value>, String> {
    let expression = format!("({CLICKABLES_FN})().map({CLICKABLE_DESCRIBE_JS})");
    let value = evaluate_value(client, &expression)?;
    Ok(value.as_array().cloned().unwrap_or_default())
}

pub(super) fn clickable_str<'a>(clickable: &'a Value, key: &str) -> &'a str {
    clickable.get(key).and_then(|v| v.as_str()).unwrap_or("")
}

pub(super) fn clickable_disabled(clickable: &Value) -> bool {
    clickable.get("disabled").and_then(|v| v.as_bool()) == Some(true)
}

pub(crate) fn format_clickable(index: usize, clickable: &Value) -> String {
    let tag = clickable_str(clickable, "tag");
    let ty = clickable_str(clickable, "type");
    let kind = if ty.is_empty() {
        tag.to_string()
    } else {
        format!("{tag} type={ty}")
    };
    let mut line = format!(
        "{}. [{}] \"{}\"",
        index + 1,
        kind,
        clickable_str(clickable, "label")
    );
    let href = clickable_str(clickable, "href");
    if !href.is_empty() {
        line.push_str(&format!(" -> {href}"));
    }
    if clickable_disabled(clickable) {
        line.push_str(" (disabled)");
    }
    line
}

pub(super) fn normalize_label(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

pub(crate) fn label_matches(label: &str, query: &str, exact: bool) -> bool {
    let label = normalize_label(label);
    let query = normalize_label(query);
    if exact {
        label == query
    } else {
        label.contains(&query)
    }
}

pub(crate) fn list_clickables(
    port: u16,
    target_id: &str,
    filter: Option<&str>,
) -> Result<String, String> {
    let mut client = connect_page_client(port, target_id)?;
    let candidates = collect_clickables(&mut client)?;
    let mut lines = Vec::new();
    let mut matched = 0;
    for (index, clickable) in candidates.iter().enumerate() {
        if let Some(filter) = filter {
            if !label_matches(clickable_str(clickable, "label"), filter, false) {
                continue;
            }
        }
        matched += 1;
        if lines.len() < 100 {
            lines.push(format_clickable(index, clickable));
        }
    }
    if lines.is_empty() {
        return Ok(match filter {
            Some(filter) => {
                format!(
                    "no clickable elements match \"{filter}\" ({})",
                    candidates.len()
                )
            }
            None => "no clickable elements on the page".to_string(),
        });
    }
    let mut out = lines.join("\n");
    if matched > lines.len() {
        out.push_str(&format!("\n... and {} more", matched - lines.len()));
    }
    Ok(out)
}

pub(crate) fn click_text(
    port: u16,
    target_id: &str,
    text: &str,
    exact: bool,
    index: Option<usize>,
) -> Result<String, String> {
    let mut client = connect_page_client(port, target_id)?;
    let candidates = collect_clickables(&mut client)?;
    let matches: Vec<usize> = candidates
        .iter()
        .enumerate()
        .filter(|(_, clickable)| {
            !clickable_disabled(clickable)
                && label_matches(clickable_str(clickable, "label"), text, exact)
        })
        .map(|(index, _)| index)
        .collect();
    let chosen = match (matches.len(), index) {
        (0, _) => {
            return Err(format!(
                "no clickable element matches \"{text}\" ({} clickable elements on the page)",
                candidates.len()
            ));
        }
        (1, _) => matches[0],
        (_, Some(number)) => {
            let idx = number.saturating_sub(1);
            if !matches.contains(&idx) {
                return Err(format!(
                    "index {number} does not match \"{text}\"; matching numbers: {}",
                    matches
                        .iter()
                        .map(|i| (i + 1).to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
            idx
        }
        (_, None) => {
            let listing = matches
                .iter()
                .map(|&i| format_clickable(i, &candidates[i]))
                .collect::<Vec<_>>()
                .join("\n");
            return Err(format!(
                "\"{text}\" matches {} clickable elements; pass 'index' to choose one:\n{listing}",
                matches.len()
            ));
        }
    };
    let expected_label = clickable_str(&candidates[chosen], "label");
    let expression = format!(
        "(() => {{ const els = ({CLICKABLES_FN})(); const el = els[{chosen}]; \
         if (!el) return null; \
         const desc = ({CLICKABLE_DESCRIBE_JS})(el); \
         el.scrollIntoView({{ block: 'center', inline: 'center', behavior: 'instant' }}); \
         const r = el.getBoundingClientRect(); \
         return {{ x: r.x + r.width / 2, y: r.y + r.height / 2, label: desc.label, disabled: desc.disabled }}; }})()"
    );
    let point = evaluate_value(&mut client, &expression)?;
    let (x, y) = verify_clicked_candidate(chosen, expected_label, &point)?;
    dispatch_click(&mut client, x, y)?;
    Ok(format!("clicked \"{expected_label}\" at ({x:.0}, {y:.0})"))
}

pub(crate) fn verify_clicked_candidate(
    chosen: usize,
    expected_label: &str,
    point: &Value,
) -> Result<(f64, f64), String> {
    if point.is_null() {
        return Err(format!(
            "clickable element {} is no longer on the page",
            chosen + 1
        ));
    }
    if clickable_disabled(point) {
        return Err(format!(
            "clickable element {} (\"{expected_label}\") became disabled before click",
            chosen + 1
        ));
    }
    let actual_label = clickable_str(point, "label");
    if normalize_label(actual_label) != normalize_label(expected_label) {
        return Err(format!(
            "clickable element {} changed from \"{expected_label}\" to \"{actual_label}\" before click; retry click_text",
            chosen + 1
        ));
    }
    let x = point
        .get("x")
        .and_then(|v| v.as_f64())
        .ok_or_else(|| format!("clickable element {} is no longer on the page", chosen + 1))?;
    let y = point
        .get("y")
        .and_then(|v| v.as_f64())
        .ok_or_else(|| format!("clickable element {} is no longer on the page", chosen + 1))?;
    Ok((x, y))
}

pub(super) fn key_info(key: &str) -> (String, i64, Option<String>) {
    // Maps to (code, windowsVirtualKeyCode, text). text is set only for keys that produce character
    // input.
    match key {
        "Enter" => ("Enter".to_string(), 13, Some("\r".to_string())),
        "Escape" => ("Escape".to_string(), 27, None),
        "Tab" => ("Tab".to_string(), 9, None),
        "Backspace" => ("Backspace".to_string(), 8, None),
        "Delete" => ("Delete".to_string(), 46, None),
        "ArrowUp" => ("ArrowUp".to_string(), 38, None),
        "ArrowDown" => ("ArrowDown".to_string(), 40, None),
        "ArrowLeft" => ("ArrowLeft".to_string(), 37, None),
        "ArrowRight" => ("ArrowRight".to_string(), 39, None),
        "Home" => ("Home".to_string(), 36, None),
        "End" => ("End".to_string(), 35, None),
        "PageUp" => ("PageUp".to_string(), 33, None),
        "PageDown" => ("PageDown".to_string(), 34, None),
        " " | "Space" => ("Space".to_string(), 32, Some(" ".to_string())),
        other if other.chars().count() == 1 => {
            let ch = other.chars().next().unwrap();
            let code = if ch.is_ascii_alphabetic() {
                format!("Key{}", ch.to_ascii_uppercase())
            } else if ch.is_ascii_digit() {
                format!("Digit{ch}")
            } else {
                String::new()
            };
            (
                code,
                ch.to_ascii_uppercase() as i64,
                Some(other.to_string()),
            )
        }
        other => (other.to_string(), 0, None),
    }
}

pub(crate) fn dispatch_key(
    port: u16,
    target_id: &str,
    key: &str,
    modifiers: u64,
) -> Result<(), String> {
    let mut client = connect_page_client(port, target_id)?;
    let (code, virtual_key_code, text) = key_info(key);
    let mut down = serde_json::json!({
        "method": "Input.dispatchKeyEvent",
        "params": {
            "type": if text.is_some() { "keyDown" } else { "rawKeyDown" },
            "key": key,
            "code": code,
            "windowsVirtualKeyCode": virtual_key_code,
            "nativeVirtualKeyCode": virtual_key_code,
            "modifiers": modifiers
        }
    });
    if let Some(text) = &text {
        down["params"]["text"] = serde_json::json!(text);
        down["params"]["unmodifiedText"] = serde_json::json!(text);
    }
    client.call(down)?;
    client.call(serde_json::json!({
        "method": "Input.dispatchKeyEvent",
        "params": {
            "type": "keyUp",
            "key": key,
            "code": code,
            "windowsVirtualKeyCode": virtual_key_code,
            "nativeVirtualKeyCode": virtual_key_code,
            "modifiers": modifiers
        }
    }))?;
    Ok(())
}

pub(super) fn validate_input_files(files: &[String]) -> Result<Vec<String>, String> {
    files
        .iter()
        .map(|path| {
            allowed_input_path(Path::new(path))
                .map(|resolved| resolved.to_string_lossy().into_owned())
        })
        .collect()
}

pub(crate) fn set_file_input_files(
    port: u16,
    target_id: &str,
    files: &[String],
) -> Result<(), String> {
    if files.is_empty() {
        return Err("upload_file fallback requires at least one file".to_string());
    }
    let validated = validate_input_files(files)?;
    let mut client = connect_page_client(port, target_id)?;
    let object_id = first_file_input_object_id(&mut client)?;
    let outcome = client.call(serde_json::json!({
        "method": "DOM.setFileInputFiles",
        "params": {
            "objectId": object_id,
            "files": validated
        }
    }));
    release_object(&mut client, &object_id);
    outcome?;
    Ok(())
}

/// Hands files to the `input[type=file]` matched by the selector. Not using the file chooser leaves
/// no way to steal another session's chooser, and on pages with several file inputs the caller
/// decides which one gets the attachment. `iframe >>> input` reaches inside iframes.
pub(crate) fn set_file_input(
    port: u16,
    target_id: &str,
    selector: &str,
    files: &[String],
) -> Result<(), String> {
    if files.is_empty() {
        return Err("set_file_input requires at least one file".to_string());
    }
    let validated = validate_input_files(files)?;
    let mut client = connect_page_client(port, target_id)?;
    let located = frame::locate(&mut client, selector)?;
    let outcome = if frame::is_file_input(&mut client, &located)? {
        frame::set_files(&mut client, &located, &validated)
    } else {
        Err(frame::not_file_input(&mut client, &located, selector))
    };
    located.release(&mut client);
    outcome
}

/// CDP key modifier bit for the platform's Select-All shortcut (`Meta` = 4 on macOS, `Ctrl` = 2
/// elsewhere).
pub(crate) fn select_all_modifiers_for_os(os: &str) -> u64 {
    if os == "macos" { 4 } else { 2 }
}

/// Gives the selector's element real focus and inserts the string with `Input.insertText`. This
/// follows the same path as real key input, so the value sticks even in frameworks (some
/// React-based ATSs) whose state is not updated by a native value setter plus an `input` event.
pub(crate) fn type_into(
    port: u16,
    target_id: &str,
    selector: &str,
    text: &str,
    clear: bool,
) -> Result<(), String> {
    let mut client = connect_page_client(port, target_id)?;
    let located = frame::locate(&mut client, selector)?;
    let focused = frame::focus(&mut client, &located);
    if !matches!(focused, Ok(true)) {
        let message = match focused {
            Ok(_) => {
                frame::failure_context(&mut client, &located, selector, "could not focus selector")
            }
            Err(error) => error,
        };
        located.release(&mut client);
        return Err(message);
    }
    let dom_selected = if clear {
        frame::select_all(&mut client, &located).unwrap_or(false)
    } else {
        false
    };
    located.release(&mut client);
    if clear {
        if !dom_selected {
            let modifiers = select_all_modifiers_for_os(std::env::consts::OS);
            for event_type in ["keyDown", "keyUp"] {
                client.call(serde_json::json!({
                    "method": "Input.dispatchKeyEvent",
                    "params": {
                        "type": event_type,
                        "key": "a",
                        "code": "KeyA",
                        "windowsVirtualKeyCode": 65,
                        "nativeVirtualKeyCode": 65,
                        "modifiers": modifiers
                    }
                }))?;
            }
        }
        for event_type in ["keyDown", "keyUp"] {
            client.call(serde_json::json!({
                "method": "Input.dispatchKeyEvent",
                "params": {
                    "type": event_type,
                    "key": "Delete",
                    "code": "Delete",
                    "windowsVirtualKeyCode": 46,
                    "nativeVirtualKeyCode": 46
                }
            }))?;
        }
    }
    client.call(serde_json::json!({
        "method": "Input.insertText",
        "params": {"text": text}
    }))?;
    Ok(())
}

/// Finds the file input used by the `upload_file` fallback. Inputs inside a form are checked first
/// so that sites with a hidden input at the top of the page do not miss the real attachment field.
pub(super) fn first_file_input_object_id(client: &mut CdpClient) -> Result<String, String> {
    for selector in ["form input[type=file]", "input[type=file]"] {
        let selector_json = serde_json::json!(selector).to_string();
        if let Some(object_id) =
            evaluate_object_id(client, &format!("document.querySelector({selector_json})"))?
        {
            return Ok(object_id);
        }
    }
    Err("no input[type=file] for upload_file fallback".to_string())
}
