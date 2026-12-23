use std::io::{self, Write};

use clap::ValueEnum;
use serde_json::Value;
use unicode_width::UnicodeWidthStr;

use crate::error::{Result, other};

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum OutputFormat {
    Json,
    Text,
    Table,
}

pub struct Response {
    pub value: Value,
    pub text: Option<String>,
}

/// Writes to stdout and treats a closed pipe as success: the consumer (`head`, a failed `python3`)
/// has stopped reading, and the command has already done its work.
pub fn print_stdout(text: &str) -> Result<()> {
    write_tolerating_closed_pipe(&mut io::stdout().lock(), text)
}

pub(crate) fn write_tolerating_closed_pipe(writer: &mut impl Write, text: &str) -> Result<()> {
    match writer
        .write_all(text.as_bytes())
        .and_then(|_| writer.flush())
    {
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        Err(error) => Err(other(format!("failed to write stdout: {error}"))),
        Ok(()) => Ok(()),
    }
}

pub fn render(title: &str, response: Response, format: OutputFormat) -> Result<String> {
    Ok(match format {
        OutputFormat::Json => {
            let mut out = serde_json::to_string_pretty(&response.value)
                .map_err(|error| other(error.to_string()))?;
            out.push('\n');
            out
        }
        OutputFormat::Text => match response.text {
            Some(text) => text,
            None => {
                let mut out = String::new();
                text(&response.value, None, &mut out);
                out
            }
        },
        OutputFormat::Table => {
            let mut out = String::new();
            table(title, &response.value, &mut out);
            out
        }
    })
}

fn scalar(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::String(string) => string.clone(),
        other => other.to_string(),
    }
}

fn is_scalar(value: &Value) -> bool {
    !matches!(value, Value::Array(_) | Value::Object(_))
}

fn is_inline_cell(value: &Value) -> bool {
    is_scalar(value)
        || matches!(value, Value::Array(items) if !items.is_empty() && items.iter().all(is_scalar))
}

fn sanitize_table_single_line(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\t' => out.push_str("    "),
            '\n' | '\r' => out.push(' '),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

fn sanitize_cell_line(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\t' => out.push_str("    "),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

fn line(label: Option<&str>, values: Vec<String>, out: &mut String) {
    let mut fields = Vec::new();
    if let Some(label) = label {
        fields.push(label.to_uppercase());
    }
    fields.extend(values);
    out.push_str(&fields.join("\t"));
    out.push('\n');
}

fn text(value: &Value, label: Option<&str>, out: &mut String) {
    match value {
        Value::Object(map) => {
            let scalars: Vec<String> = map
                .values()
                .filter(|value| is_scalar(value))
                .map(scalar)
                .collect();
            if !scalars.is_empty() {
                line(label, scalars, out);
            }
            for (key, value) in map.iter().filter(|(_, value)| !is_scalar(value)) {
                text(value, Some(key), out);
            }
        }
        Value::Array(items) if items.iter().all(is_scalar) => {
            if !items.is_empty() {
                line(label, items.iter().map(scalar).collect(), out);
            }
        }
        Value::Array(items) => {
            for item in items {
                text(item, label, out);
            }
        }
        value => line(label, vec![scalar(value)], out),
    }
}

fn cell_lines(value: &Value) -> Vec<String> {
    let rendered = match value {
        Value::Array(items) => items.iter().map(scalar).collect::<Vec<_>>().join("\n"),
        value => scalar(value),
    };
    let lines: Vec<String> = rendered.lines().map(sanitize_cell_line).collect();
    if lines.is_empty() {
        vec![String::new()]
    } else {
        lines
    }
}

fn pad(value: &str, width: usize) -> String {
    format!("{value}{}", " ".repeat(width.saturating_sub(value.width())))
}

fn render_empty_box(clean_title: &str, out: &mut String) {
    let width = clean_title.width();
    out.push_str(&format!("{}\n", "-".repeat(width + 4)));
    out.push_str(&format!("| {} |\n", pad(clean_title, width)));
    out.push_str(&format!("+{}+\n", "-".repeat(width + 2)));
}

fn table(title: &str, value: &Value, out: &mut String) {
    let clean_title = sanitize_table_single_line(title);
    match value {
        Value::Object(map) => {
            let rows: Vec<(String, Vec<String>)> = map
                .iter()
                .filter(|(_, value)| is_inline_cell(value))
                .map(|(key, value)| (sanitize_table_single_line(key), cell_lines(value)))
                .collect();
            let children: Vec<(&String, &Value)> = map
                .iter()
                .filter(|(_, value)| !is_inline_cell(value))
                .collect();
            if !rows.is_empty() {
                let key_width = rows.iter().map(|(key, _)| key.width()).max().unwrap_or(0);
                let value_width = rows
                    .iter()
                    .flat_map(|(_, lines)| lines.iter().map(|line| line.width()))
                    .max()
                    .unwrap_or(0);
                let inner = (key_width + value_width + 5).max(clean_title.width() + 2);
                let value_width = inner - key_width - 5;
                out.push_str(&format!("{}\n", "-".repeat(inner + 2)));
                let left = (inner - clean_title.width()) / 2;
                out.push_str(&format!(
                    "|{}{}{}|\n",
                    " ".repeat(left),
                    clean_title,
                    " ".repeat(inner - clean_title.width() - left)
                ));
                let border = format!(
                    "+{}+{}+\n",
                    "-".repeat(key_width + 2),
                    "-".repeat(value_width + 2)
                );
                out.push_str(&border);
                for (key, lines) in &rows {
                    for (index, line) in lines.iter().enumerate() {
                        let key = if index == 0 { key.as_str() } else { "" };
                        out.push_str(&format!(
                            "| {} | {} |\n",
                            pad(key, key_width),
                            pad(line, value_width)
                        ));
                    }
                }
                out.push_str(&border);
                for (key, value) in children {
                    table(key, value, out);
                }
            } else if !children.is_empty() {
                for (key, value) in children {
                    table(key, value, out);
                }
            } else {
                render_empty_box(&clean_title, out);
            }
        }
        Value::Array(items) if items.is_empty() => {
            render_empty_box(&clean_title, out);
        }
        Value::Array(items) if !items.iter().all(is_scalar) => {
            for item in items {
                table(title, item, out);
            }
        }
        value => {
            let lines = cell_lines(value);
            let width = lines
                .iter()
                .map(|line| line.width())
                .max()
                .unwrap_or(0)
                .max(clean_title.width());
            out.push_str(&format!("{}\n", "-".repeat(width + 4)));
            out.push_str(&format!("| {} |\n", pad(&clean_title, width)));
            out.push_str(&format!("+{}+\n", "-".repeat(width + 2)));
            for line in lines {
                out.push_str(&format!("| {} |\n", pad(&line, width)));
            }
            out.push_str(&format!("+{}+\n", "-".repeat(width + 2)));
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn text_puts_scalars_on_one_line_and_lists_under_their_key() {
        let value = json!({
            "Channel": "email",
            "Sealed": false,
            "Attachments": [{"Path": "a.pdf", "Bytes": 3}],
            "To": ["a@example.com", "b@example.com"],
        });
        let mut out = String::new();
        text(&value, None, &mut out);
        assert_eq!(
            out,
            "email\tFalse\nATTACHMENTS\ta.pdf\t3\nTO\ta@example.com\tb@example.com\n"
        );
    }

    #[test]
    fn table_aligns_wide_characters() {
        let mut out = String::new();
        table("Review", &json!({"Body": "本文\nab"}), &mut out);
        let widths: Vec<usize> = out.lines().map(UnicodeWidthStr::width).collect();
        assert!(widths.windows(2).all(|pair| pair[0] == pair[1]), "{out}");
    }

    pub(crate) fn assert_closed_table_blocks(rendered: &str) {
        let lines: Vec<&str> = rendered.lines().collect();
        assert!(!lines.is_empty(), "expected non-empty table output");
        let mut index = 0;
        while index < lines.len() {
            let top = lines[index];
            assert!(
                top.len() >= 4 && top.bytes().all(|b| b == b'-'),
                "expected top border of '-' at line {index}, got {top:?} in:\n{rendered}"
            );
            let expected_width = top.width();
            index += 1;
            assert!(
                index < lines.len(),
                "dangling top border without body in:\n{rendered}"
            );
            assert!(
                lines[index].starts_with('|') && lines[index].ends_with('|'),
                "expected title line at {index}, got {:?} in:\n{rendered}",
                lines[index]
            );
            assert_eq!(lines[index].width(), expected_width, "in:\n{rendered}");
            index += 1;
            assert!(
                index < lines.len(),
                "dangling header without closing border in:\n{rendered}"
            );
            let sep = lines[index];
            assert!(
                sep.starts_with('+') && sep.ends_with('+'),
                "expected '+...+' border after title at {index}, got {sep:?} in:\n{rendered}"
            );
            assert_eq!(sep.width(), expected_width, "in:\n{rendered}");
            index += 1;
            if index < lines.len() && lines[index].starts_with('|') {
                while index < lines.len() && lines[index].starts_with('|') {
                    assert!(
                        lines[index].ends_with('|'),
                        "unclosed row at {index} in:\n{rendered}"
                    );
                    assert_eq!(lines[index].width(), expected_width, "in:\n{rendered}");
                    index += 1;
                }
                assert!(
                    index < lines.len()
                        && lines[index].starts_with('+')
                        && lines[index].ends_with('+'),
                    "missing bottom '+...+' border at {index} in:\n{rendered}"
                );
                assert_eq!(lines[index].width(), expected_width, "in:\n{rendered}");
                index += 1;
            }
        }
    }

    #[test]
    fn table_closes_wrapper_objects_and_renders_empty_arrays_consistently() {
        let profiles = render(
            "ListProfiles",
            Response {
                value: json!({"Profiles": [{"Name": "default", "UserDataDir": "~/.config/cdt"}]}),
                text: None,
            },
            OutputFormat::Table,
        )
        .unwrap();
        assert!(!profiles.contains("ListProfiles"), "{profiles}");
        assert!(profiles.contains("Profiles"), "{profiles}");
        assert_closed_table_blocks(&profiles);

        let empty_sessions = render(
            "ListSessions",
            Response {
                value: json!({"Sessions": []}),
                text: None,
            },
            OutputFormat::Table,
        )
        .unwrap();
        let one_session = render(
            "ListSessions",
            Response {
                value: json!({"Sessions": [{"SessionId": "sess-1", "Owned": false}]}),
                text: None,
            },
            OutputFormat::Table,
        )
        .unwrap();
        assert!(!empty_sessions.contains("ListSessions"), "{empty_sessions}");
        assert!(!one_session.contains("ListSessions"), "{one_session}");
        assert!(empty_sessions.contains("| Sessions |"), "{empty_sessions}");
        assert!(one_session.contains("Sessions"), "{one_session}");
        assert_closed_table_blocks(&empty_sessions);
        assert_closed_table_blocks(&one_session);

        let empty_obj = render(
            "EmptyObject",
            Response {
                value: json!({}),
                text: None,
            },
            OutputFormat::Table,
        )
        .unwrap();
        assert_closed_table_blocks(&empty_obj);
    }
}
