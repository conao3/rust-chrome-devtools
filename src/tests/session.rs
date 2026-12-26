//! The session registry.

use crate::router::*;
use std::time::Duration;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

#[test]
fn set_page_drops_target_id_when_the_page_changes() {
    let mut registry = SessionRegistry::default();
    let session = registry.create();
    registry
        .set_page(&session.id, 1, true, Some("about:blank".to_string()))
        .unwrap();
    registry.set_target_id(&session.id, Some("TARGET1".to_string()));
    assert_eq!(
        registry.sessions[&session.id].target_id.as_deref(),
        Some("TARGET1")
    );

    // Re-recording the same page keeps the target id (the case where goto only navigated within the
    // page).
    registry
        .set_page(
            &session.id,
            1,
            true,
            Some("https://example.com/".to_string()),
        )
        .unwrap();
    assert_eq!(
        registry.sessions[&session.id].target_id.as_deref(),
        Some("TARGET1")
    );

    // Moving to another page invalidates the target id.
    registry.set_page(&session.id, 2, false, None).unwrap();
    assert_eq!(registry.sessions[&session.id].target_id, None);
}

#[test]
fn clear_page_drops_target_id() {
    let mut registry = SessionRegistry::default();
    let session = registry.create();
    registry
        .set_page(&session.id, 1, true, Some("about:blank".to_string()))
        .unwrap();
    registry.set_target_id(&session.id, Some("TARGET1".to_string()));
    registry.clear_page(&session.id);
    assert_eq!(registry.sessions[&session.id].target_id, None);
}

#[test]
fn session_without_a_watcher_reports_no_dialog_watch() {
    let mut registry = crate::router::SessionRegistry::default();
    let session = registry.create();

    registry.set_target_id(&session.id, Some("TAB-A".to_string()));

    assert!(!registry.watches_dialogs(&session.id, "TAB-A"));
    assert!(!registry.watches_dialogs(&session.id, "TAB-B"));
}

#[test]
fn generate_session_id_produces_unique_ids() {
    let mut ids = std::collections::HashSet::new();
    for _ in 0..100 {
        assert!(ids.insert(generate_session_id()));
    }
}

#[test]
fn session_registry_create_and_list() {
    let mut registry = SessionRegistry::default();
    let first = registry.create();
    let second = registry.create();
    assert_ne!(first.id, second.id);
    let listed = registry.list();
    assert_eq!(listed.len(), 2);
    assert!(listed[0].created_at <= listed[1].created_at);
}

#[test]
fn session_registry_close_removes_known_and_errors_on_unknown() {
    let mut registry = SessionRegistry::default();
    let state = registry.create();
    assert!(registry.close(&state.id).is_ok());
    assert!(registry.list().is_empty());
    let error = registry.close("sess-missing").unwrap_err();
    assert!(error.contains("unknown session"));
}

#[test]
fn session_registry_close_rejects_owned_session() {
    let mut registry = SessionRegistry::default();
    let state = registry.create();
    registry.bind(&state.id, None).unwrap();
    let error = registry.close(&state.id).unwrap_err();
    assert!(error.contains("session in use"));
}

#[test]
fn session_registry_bind_marks_owned_and_rejects_second_bind() {
    let mut registry = SessionRegistry::default();
    let state = registry.create();
    assert!(registry.bind(&state.id, Some(4242)).is_ok());
    assert!(
        registry
            .sessions
            .get(&state.id)
            .map(|session| session.owned)
            .unwrap_or(false)
    );
    let error = registry.bind(&state.id, None).unwrap_err();
    assert!(error.contains("session in use"));
    assert!(error.contains("held by pid 4242 for "), "error: {error}");
}

#[test]
fn session_registry_bind_allows_another_session_to_bind() {
    let mut registry = SessionRegistry::default();
    let first = registry.create();
    let second = registry.create();
    registry.bind(&first.id, None).unwrap();
    registry.bind(&second.id, None).unwrap();
    assert!(registry.sessions.get(&first.id).unwrap().owned);
    assert!(registry.sessions.get(&second.id).unwrap().owned);
}

#[test]
fn session_registry_unbind_clears_owned() {
    let mut registry = SessionRegistry::default();
    let state = registry.create();
    registry.bind(&state.id, None).unwrap();
    registry.unbind(&state.id);
    let session = registry.sessions.get(&state.id).unwrap();
    assert!(!session.owned);
}

#[test]
fn session_registry_touch_updates_last_used_at() {
    let mut registry = SessionRegistry::default();
    let state = registry.create();
    let before = SystemTime::now() - Duration::from_secs(60);
    registry.sessions.get_mut(&state.id).unwrap().last_used_at = before;
    registry.touch(&state.id);
    let after = registry.sessions.get(&state.id).unwrap().last_used_at;
    assert!(after > before);
}

#[test]
fn session_registry_reap_expired_drops_only_expired_unowned_sessions() {
    let mut registry = SessionRegistry::default();
    let fresh = registry.create();
    let expired_idle = registry.create();
    let expired_owned = registry.create();
    let stale = SystemTime::now() - SESSION_IDLE_TTL - Duration::from_secs(60);
    let idle = registry.sessions.get_mut(&expired_idle.id).unwrap();
    idle.last_used_at = stale;
    idle.page_id = Some(1);
    let owned = registry.sessions.get_mut(&expired_owned.id).unwrap();
    owned.last_used_at = stale;
    owned.owned = true;
    registry.reap_expired(SESSION_IDLE_TTL);
    let remaining: Vec<_> = registry
        .list()
        .into_iter()
        .map(|session| session.id)
        .collect();
    assert!(remaining.contains(&fresh.id));
    assert!(remaining.contains(&expired_owned.id));
    assert!(!remaining.contains(&expired_idle.id));
}

#[test]
fn session_registry_reap_expired_keeps_pageless_sessions_longer() {
    let mut registry = SessionRegistry::default();
    let pageless = registry.create();
    let with_page = registry.create();
    let stale = SystemTime::now() - SESSION_IDLE_TTL - Duration::from_secs(60);
    registry
        .sessions
        .get_mut(&pageless.id)
        .unwrap()
        .last_used_at = stale;
    let page_session = registry.sessions.get_mut(&with_page.id).unwrap();
    page_session.last_used_at = stale;
    page_session.page_id = Some(7);
    registry.reap_expired(SESSION_IDLE_TTL);
    assert!(registry.sessions.contains_key(&pageless.id));
    assert!(!registry.sessions.contains_key(&with_page.id));

    let ancient = SystemTime::now() - PAGELESS_SESSION_IDLE_TTL - Duration::from_secs(60);
    registry
        .sessions
        .get_mut(&pageless.id)
        .unwrap()
        .last_used_at = ancient;
    registry.reap_expired(SESSION_IDLE_TTL);
    assert!(!registry.sessions.contains_key(&pageless.id));
}

#[test]
fn unknown_session_message_names_why_the_session_is_gone() {
    let mut registry = SessionRegistry::default();
    let reaped = registry.create();
    let closed = registry.create();
    let dropped = registry.create();
    let stale = SystemTime::now() - SESSION_IDLE_TTL - Duration::from_secs(60);
    let reaped_state = registry.sessions.get_mut(&reaped.id).unwrap();
    reaped_state.last_used_at = stale;
    reaped_state.page_id = Some(3);
    registry.reap_expired(SESSION_IDLE_TTL);
    registry.close(&closed.id).unwrap();
    registry.clear_sessions("devtools unreachable");

    let message = registry.unknown_session_message(&reaped.id);
    assert!(message.starts_with(&format!("unknown session: {}", reaped.id)));
    assert!(message.contains("reaped after 2h01m idle"), "{message}");
    assert!(message.contains("reaped after 2h00m"), "{message}");

    let message = registry.unknown_session_message(&closed.id);
    assert!(
        message.contains("closed by session close-session"),
        "{message}"
    );

    let message = registry.unknown_session_message(&dropped.id);
    assert!(message.contains("`devtools unreachable`"), "{message}");

    let message = registry.unknown_session_message("sess-never");
    assert!(message.contains("no record"), "{message}");
    assert!(
        registry
            .bind(&reaped.id, None)
            .unwrap_err()
            .contains("reaped")
    );
}

#[test]
fn unix_secs_returns_zero_for_unix_epoch() {
    assert_eq!(unix_secs(UNIX_EPOCH), 0);
}

#[test]
fn a_page_of_another_session_is_not_closable() {
    let mut registry = SessionRegistry::default();
    let opener = registry.create().id;
    let selector = registry.create().id;
    let pageless = registry.create().id;
    registry.set_page(&opener, 3, true, None).unwrap();

    let error = registry
        .check_page_closable(Some(&pageless), 3)
        .unwrap_err();
    assert!(error.contains(&opener), "{error}");
    assert!(registry.check_page_closable(None, 3).is_err());
    assert!(registry.check_page_closable(Some(&opener), 3).is_ok());
    assert!(registry.check_page_closable(Some(&pageless), 4).is_ok());

    // Selecting a tab does not take it from the session that opened it.
    registry.set_page(&selector, 3, false, None).unwrap();
    assert!(registry.check_page_closable(Some(&selector), 3).is_err());
    assert!(registry.check_page_closable(Some(&opener), 3).is_ok());

    // A tab no session opened belongs to every session that selected it.
    registry.set_page(&opener, 5, false, None).unwrap();
    registry.set_page(&selector, 5, false, None).unwrap();
    assert!(registry.check_page_closable(Some(&selector), 5).is_ok());
    assert!(registry.check_page_closable(Some(&pageless), 5).is_err());
}
