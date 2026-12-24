//! Properties checked over generated inputs.

use std::time::Duration;

pub(crate) struct SplitMix64(u64);

impl SplitMix64 {
    pub(crate) fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub(crate) fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E3779B97F4A7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D049BB133111EB);
        z ^ (z >> 31)
    }

    pub(crate) fn range(&mut self, upper: usize) -> usize {
        if upper <= 1 {
            0
        } else {
            (self.next_u64() as usize) % upper
        }
    }

    pub(crate) fn next_bool(&mut self) -> bool {
        self.next_u64() & 1 == 1
    }

    pub(crate) fn hostile_string(&mut self, min_len: usize, max_len: usize) -> String {
        const TOKENS: &[&str] = &[
            "a",
            "Z",
            "0",
            " ",
            "  ",
            "\t",
            "\n",
            "\r",
            "\r\n",
            "\0",
            "\x07",
            "\x1b",
            "%",
            "%20",
            "%25",
            "%0A",
            "%ZZ",
            "=",
            ",",
            "\"",
            "\\",
            "{",
            "}",
            "[",
            "]",
            "owned=false",
            "page=999",
            "target_id=SPOOF",
            "error=fake",
            "本文",
            "日本語",
            "🧪",
        ];
        let target_tokens = min_len + self.range(max_len.saturating_sub(min_len) + 1);
        let mut out = String::new();
        for _ in 0..target_tokens {
            out.push_str(TOKENS[self.range(TOKENS.len())]);
        }
        if min_len > 0 && out.is_empty() {
            out.push('x');
        }
        out
    }

    pub(crate) fn arbitrary_json(&mut self, depth: usize) -> serde_json::Value {
        if depth == 0 {
            return match self.range(6) {
                0 => serde_json::Value::Null,
                1 => serde_json::Value::Bool(self.next_bool()),
                2 => serde_json::json!(self.next_u64() % 100_000),
                3 => serde_json::Value::String(self.hostile_string(0, 6)),
                4 => serde_json::json!([]),
                _ => serde_json::json!({}),
            };
        }
        match self.range(6) {
            0 => serde_json::Value::Null,
            1 => serde_json::Value::Bool(self.next_bool()),
            2 => serde_json::json!((self.next_u64() % 10_000) as i64 - 5_000),
            3 => serde_json::Value::String(self.hostile_string(0, 8)),
            4 => {
                let len = self.range(4);
                let items: Vec<serde_json::Value> =
                    (0..len).map(|_| self.arbitrary_json(depth - 1)).collect();
                serde_json::Value::Array(items)
            }
            _ => {
                let len = self.range(4);
                let mut map = serde_json::Map::new();
                for idx in 0..len {
                    let key = if self.next_bool() {
                        format!("k{idx}_{}", self.hostile_string(0, 4))
                    } else {
                        self.hostile_string(0, 4)
                    };
                    map.insert(key, self.arbitrary_json(depth - 1));
                }
                serde_json::Value::Object(map)
            }
        }
    }
}

#[test]
fn pbt_format_session_line_and_control_error_roundtrip_arbitrary_strings() {
    use crate::cli::session_value;
    use crate::router::{
        SessionState, decode_control_error, format_control_error_line, format_session_line,
    };
    use std::time::{Duration, UNIX_EPOCH};

    let mut rng = SplitMix64::new(0xC0DE_CAFE_2026_0901);
    for case_idx in 0..500 {
        let id = format!("sess-{:016x}", rng.next_u64());
        let created_secs = rng.next_u64() % 2_000_000_000;
        let last_used_secs = created_secs + (rng.next_u64() % 10_000);
        let owned = rng.next_bool();
        let owner_pid = rng
            .next_bool()
            .then(|| (rng.next_u64() % 65_535) as u32 + 1);
        let page_id = rng.next_bool().then(|| rng.next_u64() % 1_000);
        let page_created_by_daemon = rng.next_bool();
        let page_url = rng.next_bool().then(|| rng.hostile_string(1, 12));
        let target_id = rng.next_bool().then(|| rng.hostile_string(1, 10));
        let snapshot_epoch = rng.next_u64() % 100_000;

        let state = SessionState {
            id: id.clone(),
            created_at: UNIX_EPOCH + Duration::from_secs(created_secs),
            last_used_at: UNIX_EPOCH + Duration::from_secs(last_used_secs),
            owned,
            owner_pid,
            owned_since: None,
            page_id,
            page_created_by_daemon,
            page_url: page_url.clone(),
            target_id: target_id.clone(),
            dialog_watcher: None,
            snapshot_epoch,
            uid_bindings: std::collections::HashMap::new(),
            page_ids_stale: false,
        };

        let wire = format_session_line(&state);
        assert!(
            !wire.contains('\n') && !wire.contains('\r'),
            "case {case_idx}: multiline session wire: {wire:?}"
        );
        let decoded = session_value(&wire);
        assert_eq!(decoded["SessionId"], id, "case {case_idx}");
        assert_eq!(decoded["Created"], created_secs, "case {case_idx}");
        assert_eq!(decoded["LastUsed"], last_used_secs, "case {case_idx}");
        assert_eq!(decoded["Owned"], owned, "case {case_idx}");
        assert_eq!(
            decoded["OwnerPid"],
            owner_pid
                .map(serde_json::Value::from)
                .unwrap_or(serde_json::Value::Null),
            "case {case_idx}"
        );
        assert_eq!(
            decoded["Page"],
            page_id
                .map(serde_json::Value::from)
                .unwrap_or(serde_json::Value::Null),
            "case {case_idx}"
        );
        assert_eq!(
            decoded["PageCreatedByDaemon"], page_created_by_daemon,
            "case {case_idx}"
        );
        assert_eq!(
            decoded["PageUrl"],
            page_url
                .clone()
                .map(serde_json::Value::String)
                .unwrap_or(serde_json::Value::Null),
            "case {case_idx}: wire={wire:?}"
        );
        assert_eq!(
            decoded["TargetId"],
            target_id
                .clone()
                .map(serde_json::Value::String)
                .unwrap_or(serde_json::Value::Null),
            "case {case_idx}: wire={wire:?}"
        );
        assert_eq!(decoded["SnapshotEpoch"], snapshot_epoch, "case {case_idx}");

        let err_msg = rng.hostile_string(0, 14);
        let err_wire = format_control_error_line(&err_msg);
        assert!(
            !err_wire.contains('\n') && !err_wire.contains('\r'),
            "case {case_idx}: multiline error wire: {err_wire:?}"
        );
        assert_eq!(
            decode_control_error(&err_wire).as_deref(),
            Some(err_msg.as_str()),
            "case {case_idx}"
        );
    }
}

#[test]
fn pbt_parse_shorthand_step_never_panics_and_matches_json_steps() {
    use crate::batch::{parse_shorthand_step, parse_steps};

    let mut rng = SplitMix64::new(0xB47C_4000_2026_0902);

    // 1. Arbitrary hostile inputs never panic.
    for _ in 0..500 {
        let raw = rng.hostile_string(0, 20);
        let _ = parse_shorthand_step(&raw);
        let _ = parse_steps(&[raw]);
    }

    // 2. Valid shorthand steps parse identically to their JSON step objects.
    const TOOLS: &[&str] = &[
        "goto",
        "evaluate_script",
        "take_snapshot",
        "click_selector",
        "navigate_page",
    ];
    const LABELS: &[&str] = &["step1", "nav_check", "title-read", "snap_0"];
    for case_idx in 0..300 {
        let (json_step, shorthand) = if rng.next_bool() {
            let tool = TOOLS[rng.range(TOOLS.len())];
            let args_val = serde_json::json!({
                "query": rng.hostile_string(0, 8),
                "nested": [rng.hostile_string(0, 5), {"eq": "a=b,c=d"}],
                "flag": rng.next_bool(),
            });
            let mut obj = serde_json::Map::new();
            let mut parts = vec![
                "Type=tool".to_string(),
                format!("Name={tool}"),
                format!("Args={}", serde_json::to_string(&args_val).unwrap()),
            ];
            obj.insert("Type".to_string(), serde_json::json!("tool"));
            obj.insert("Name".to_string(), serde_json::json!(tool));
            obj.insert("Args".to_string(), args_val);
            if rng.next_bool() {
                let label = LABELS[rng.range(LABELS.len())];
                parts.push(format!("Label={label}"));
                obj.insert("Label".to_string(), serde_json::json!(label));
            }
            if rng.next_bool() {
                let policy = if rng.next_bool() { "continue" } else { "stop" };
                parts.push(format!("OnError={policy}"));
                obj.insert("OnError".to_string(), serde_json::json!(policy));
            }
            (serde_json::Value::Object(obj), parts.join(","))
        } else {
            let ms = rng.next_u64() % 60_000;
            let mut obj = serde_json::Map::new();
            let mut parts = vec!["Type=sleep_ms".to_string(), format!("Ms={ms}")];
            obj.insert("Type".to_string(), serde_json::json!("sleep_ms"));
            obj.insert("Ms".to_string(), serde_json::json!(ms));
            if rng.next_bool() {
                let label = LABELS[rng.range(LABELS.len())];
                parts.push(format!("Label={label}"));
                obj.insert("Label".to_string(), serde_json::json!(label));
            }
            (serde_json::Value::Object(obj), parts.join(", "))
        };

        let from_shorthand = parse_steps(std::slice::from_ref(&shorthand))
            .unwrap_or_else(|err| panic!("case {case_idx} failed on {shorthand}: {err}"));
        let from_json = parse_steps(&[json_step.to_string()]).unwrap();
        assert_eq!(from_shorthand, from_json, "case {case_idx}: {shorthand}");
    }
}

#[test]
fn pbt_output_table_closes_borders_and_matches_display_widths_for_arbitrary_json() {
    use crate::output::{OutputFormat, Response, render};

    let mut rng = SplitMix64::new(0x7AB1_E000_2026_0903);
    for _ in 0..400 {
        let title = rng.hostile_string(0, 8);
        let value = rng.arbitrary_json(3);
        let rendered = render(&title, Response { value, text: None }, OutputFormat::Table).unwrap();
        for ch in rendered.chars() {
            assert!(
                ch == '\n' || !ch.is_control(),
                "unexpected control character {ch:?} in table:\n{rendered}"
            );
        }
        crate::output::tests::assert_closed_table_blocks(&rendered);
    }
}

#[test]
fn pbt_gate_enforces_reader_writer_exclusion_and_liveness() {
    use crate::mcp::{Gate, Queue};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let mut master_rng = SplitMix64::new(0x6A7E_5AFE_2026_0904);
    for schedule in 0..30 {
        let gate = Arc::new(Gate::default());
        let active_readers = Arc::new(AtomicUsize::new(0));
        let active_writers = Arc::new(AtomicUsize::new(0));
        let close_midway = schedule % 5 == 4;
        let mut handles = Vec::new();

        for worker in 0..6 {
            let seed = master_rng.next_u64() ^ ((worker as u64) << 16);
            let gate = Arc::clone(&gate);
            let active_readers = Arc::clone(&active_readers);
            let active_writers = Arc::clone(&active_writers);
            handles.push(std::thread::spawn(move || {
                let mut rng = SplitMix64::new(seed);
                for step in 0..12 {
                    if close_midway && worker == 0 && step == 6 {
                        gate.close();
                    }
                    let queue = match rng.range(3) {
                        0 => Queue::Page,
                        1 => Queue::Context,
                        _ => Queue::None,
                    };
                    let timeout = Duration::from_millis(1 + (rng.next_u64() % 15));
                    if let Ok(ticket) = Gate::enter(&gate, queue, timeout) {
                        match queue {
                            Queue::Page => {
                                let prev = active_readers.fetch_add(1, Ordering::SeqCst);
                                let _ = prev;
                                assert_eq!(
                                    active_writers.load(Ordering::SeqCst),
                                    0,
                                    "Page reader admitted while Context writer active"
                                );
                                if rng.next_bool() {
                                    std::thread::yield_now();
                                } else {
                                    std::thread::sleep(Duration::from_micros(
                                        50 + (rng.next_u64() % 400),
                                    ));
                                }
                                assert_eq!(
                                    active_writers.load(Ordering::SeqCst),
                                    0,
                                    "Context writer entered while Page reader active"
                                );
                                active_readers.fetch_sub(1, Ordering::SeqCst);
                            }
                            Queue::Context => {
                                let prev_w = active_writers.fetch_add(1, Ordering::SeqCst);
                                assert_eq!(prev_w, 0, "two Context writers active simultaneously");
                                assert_eq!(
                                    active_readers.load(Ordering::SeqCst),
                                    0,
                                    "Context writer admitted while Page readers active"
                                );
                                if rng.next_bool() {
                                    std::thread::yield_now();
                                } else {
                                    std::thread::sleep(Duration::from_micros(
                                        50 + (rng.next_u64() % 400),
                                    ));
                                }
                                assert_eq!(
                                    active_readers.load(Ordering::SeqCst),
                                    0,
                                    "Page reader entered while Context writer active"
                                );
                                active_writers.fetch_sub(1, Ordering::SeqCst);
                            }
                            Queue::None => {
                                std::thread::yield_now();
                            }
                        }
                        drop(ticket);
                    }
                }
            }));
        }

        for handle in handles {
            handle.join().unwrap();
        }
        assert_eq!(active_readers.load(Ordering::SeqCst), 0);
        assert_eq!(active_writers.load(Ordering::SeqCst), 0);
        let (readers, writer, waiting_writers, closed) = gate.snapshot_state();
        assert_eq!(readers, 0, "schedule {schedule}");
        assert!(!writer, "schedule {schedule}");
        assert_eq!(waiting_writers, 0, "schedule {schedule}");
        assert_eq!(closed, close_midway, "schedule {schedule}");
    }
}
