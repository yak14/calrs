use super::*;

async fn exists(pool: &SqlitePool, id: &str) -> bool {
    sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM bookings WHERE id = ?")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
        == 1
}

#[tokio::test]
async fn delete_ended_rows_cascades_and_rejects_active_or_foreign_rows_atomically() {
    let pool = setup_test_db().await;
    let (owner, _, et) = seed_test_data(&pool).await;
    let other = insert_role_user(&pool, "other@example.com", "user").await;
    let other_et = insert_personal_et(&pool, &other, "other-meeting").await;
    let now = Utc::now() + Duration::days(1);
    let cancelled = insert_v1_booking(&pool, &et, "a@example.com", now, 30, "cancelled", &[]).await;
    let declined = insert_v1_booking(&pool, &et, "b@example.com", now, 30, "declined", &[]).await;
    let active = insert_v1_booking(&pool, &et, "c@example.com", now, 30, "confirmed", &[]).await;
    let foreign =
        insert_v1_booking(&pool, &other_et, "d@example.com", now, 30, "cancelled", &[]).await;
    sqlx::query("INSERT INTO booking_attendees (id, booking_id, email) VALUES (?, ?, 'attendee@example.com')")
        .bind(uuid::Uuid::new_v4().to_string()).bind(&cancelled).execute(&pool).await.unwrap();

    assert!(matches!(
        delete_ended_booking_rows(&pool, &owner, &[cancelled.clone(), active.clone()]).await,
        Err(DeleteEndedError::NotAllowed)
    ));
    assert!(exists(&pool, &cancelled).await);
    assert!(matches!(
        delete_ended_booking_rows(&pool, &owner, &[cancelled.clone(), foreign.clone()]).await,
        Err(DeleteEndedError::NotAllowed)
    ));
    assert!(exists(&pool, &cancelled).await);
    assert!(matches!(
        delete_ended_booking_rows(&pool, &owner, &[cancelled.clone(), cancelled.clone()]).await,
        Err(DeleteEndedError::InvalidSelection)
    ));

    delete_ended_booking_rows(&pool, &owner, &[cancelled.clone(), declined.clone()])
        .await
        .unwrap();
    assert!(!exists(&pool, &cancelled).await);
    assert!(!exists(&pool, &declined).await);
    assert!(exists(&pool, &active).await);
    assert!(exists(&pool, &foreign).await);
    let children: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM booking_attendees WHERE booking_id = ?")
            .bind(&cancelled)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(children, 0);
}

#[tokio::test]
async fn delete_route_requires_csrf_and_only_shows_owner_action() {
    let (app, pool, session, et) = setup_test_app().await;
    let id = insert_v1_booking(
        &pool,
        &et,
        "a@example.com",
        Utc::now() + Duration::days(1),
        30,
        "declined",
        &[],
    )
    .await;
    let page = body_string(
        app.clone()
            .oneshot(get_authed("/dashboard/bookings", &session))
            .await
            .unwrap(),
    )
    .await;
    assert!(page.contains(&format!("/dashboard/bookings/{id}/delete")));
    assert!(page.contains("class=\"bk-delete-select\" type=\"checkbox\""));
    // Bulk deletion must only submit visible, selected bookings.
    assert!(page.contains("function selectedBookings()"));
    assert!(page.contains("box.closest('[hidden]')"));
    assert!(page.contains("box.checked = false"));
    assert!(page.contains("calrs:list-filtered"));
    assert!(page.contains("button.disabled = selected.length === 0"));
    assert!(page.contains("window.confirm"));
    assert!(page.contains("__COUNT__"));
    assert!(!page.contains("return !!this.elements.booking_ids.value"));
    assert!(page.contains("Permanently delete this booking?"));
    let uri = format!("/dashboard/bookings/{id}/delete");
    let response = app
        .clone()
        .oneshot(post_form(&uri, &session, "good", "_csrf=bad"))
        .await
        .unwrap();
    assert_eq!(response.status(), axum::http::StatusCode::FORBIDDEN);
    assert!(exists(&pool, &id).await);
    let response = app
        .oneshot(post_form(&uri, &session, "good", "_csrf=good"))
        .await
        .unwrap();
    assert!(response.status().is_redirection());
    assert!(!exists(&pool, &id).await);
}

#[tokio::test]
async fn delete_waits_for_resource_calendar_cleanup() {
    let pool = setup_test_db().await;
    let (owner, _, et) = seed_test_data(&pool).await;
    let id = insert_v1_booking(
        &pool,
        &et,
        "a@example.com",
        Utc::now() + Duration::days(1),
        30,
        "cancelled",
        &[],
    )
    .await;
    let uid: String = sqlx::query_scalar("SELECT uid FROM bookings WHERE id = ?")
        .bind(&id)
        .fetch_one(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO resources (id, name, feed_url) VALUES ('resource', 'Room', 'https://example.com/feed.ics')")
        .execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO resource_events (id, resource_id, uid, start_at, end_at) VALUES ('event', 'resource', ?, '2026-12-01', '2026-12-01')")
        .bind(&uid).execute(&pool).await.unwrap();
    assert!(matches!(
        delete_ended_booking_rows(&pool, &owner, std::slice::from_ref(&id)).await,
        Err(DeleteEndedError::PendingSideEffects)
    ));
    assert!(exists(&pool, &id).await);
    sqlx::query("UPDATE resource_events SET status = 'CANCELLED' WHERE id = 'event'")
        .execute(&pool)
        .await
        .unwrap();
    delete_ended_booking_rows(&pool, &owner, std::slice::from_ref(&id))
        .await
        .unwrap();
    assert!(!exists(&pool, &id).await);
}

#[tokio::test]
async fn delete_requires_successful_remote_resource_release_even_without_cached_event() {
    let pool = setup_test_db().await;
    let (owner, _, et) = seed_test_data(&pool).await;
    let id = insert_v1_booking(
        &pool,
        &et,
        "a@example.com",
        Utc::now() + Duration::days(1),
        30,
        "cancelled",
        &[],
    )
    .await;
    let uid: String = sqlx::query_scalar("SELECT uid FROM bookings WHERE id = ?")
        .bind(&id)
        .fetch_one(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO resources (id, name, feed_url, caldav_url) VALUES ('room', 'Room', 'https://example.com/feed.ics', 'https://example.com/caldav')")
        .execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO event_type_resources (event_type_id, resource_id) VALUES (?, 'room')")
        .bind(&et)
        .execute(&pool)
        .await
        .unwrap();
    assert!(matches!(
        delete_ended_booking_rows(&pool, &owner, std::slice::from_ref(&id)).await,
        Err(DeleteEndedError::PendingSideEffects)
    ));
    sqlx::query(
        "INSERT INTO booking_resource_releases (booking_uid, resource_id) VALUES (?, 'room')",
    )
    .bind(&uid)
    .execute(&pool)
    .await
    .unwrap();
    assert!(matches!(
        delete_ended_booking_rows(&pool, &owner, std::slice::from_ref(&id)).await,
        Err(DeleteEndedError::PendingSideEffects)
    ));
    sqlx::query(
        "UPDATE booking_resource_releases SET released_at = datetime('now') WHERE booking_uid = ?",
    )
    .bind(&uid)
    .execute(&pool)
    .await
    .unwrap();
    delete_ended_booking_rows(&pool, &owner, std::slice::from_ref(&id))
        .await
        .unwrap();
    assert!(!exists(&pool, &id).await);
}

#[tokio::test]
async fn failed_webhook_delivery_does_not_block_deletion() {
    let pool = setup_test_db().await;
    let (owner, _, et) = seed_test_data(&pool).await;
    let id = insert_v1_booking(
        &pool,
        &et,
        "a@example.com",
        Utc::now() + Duration::days(1),
        30,
        "declined",
        &[],
    )
    .await;
    let uid: String = sqlx::query_scalar("SELECT uid FROM bookings WHERE id = ?")
        .bind(&id)
        .fetch_one(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO webhooks (id, user_id, event_type_id, url, secret_enc) VALUES ('hook', ?, ?, 'https://example.com/hook', 'secret')")
        .bind(&owner).bind(&et).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO webhook_deliveries (id, webhook_id, booking_uid, event, payload, state, next_attempt_at) VALUES ('delivery', 'hook', ?, 'booking.cancelled', '{}', 'failed', datetime('now'))")
        .bind(&uid).execute(&pool).await.unwrap();
    delete_ended_booking_rows(&pool, &owner, std::slice::from_ref(&id))
        .await
        .unwrap();
    assert!(!exists(&pool, &id).await);
    let retained: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM webhook_deliveries WHERE booking_uid = ?")
            .bind(&uid)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(retained, 0);
}

#[tokio::test]
async fn bulk_route_deletes_selected_ended_bookings() {
    let (app, pool, session, et) = setup_test_app().await;
    let now = Utc::now() + Duration::days(1);
    let first = insert_v1_booking(&pool, &et, "a@example.com", now, 30, "cancelled", &[]).await;
    let second = insert_v1_booking(&pool, &et, "b@example.com", now, 30, "declined", &[]).await;
    let active = insert_v1_booking(&pool, &et, "c@example.com", now, 30, "confirmed", &[]).await;
    let page = body_string(
        app.clone()
            .oneshot(get_authed("/dashboard/bookings", &session))
            .await
            .unwrap(),
    )
    .await;
    assert!(page.contains("delete-ended-selected"));
    assert!(!page.contains(&format!("/dashboard/bookings/{active}/delete")));
    let response = app
        .oneshot(post_form(
            "/dashboard/bookings/delete",
            &session,
            "csrf",
            &format!("_csrf=csrf&booking_ids={first}%2C{second}"),
        ))
        .await
        .unwrap();
    assert!(response.status().is_redirection());
    assert!(!exists(&pool, &first).await);
    assert!(!exists(&pool, &second).await);
    assert!(exists(&pool, &active).await);
}

#[tokio::test]
async fn delete_waits_for_cached_api_response() {
    let pool = setup_test_db().await;
    let (owner, _, et) = seed_test_data(&pool).await;
    let id = insert_v1_booking(
        &pool,
        &et,
        "a@example.com",
        Utc::now() + Duration::days(1),
        30,
        "cancelled",
        &[],
    )
    .await;
    sqlx::query("INSERT INTO api_idempotency (user_id, key, request_hash, status, response, created_at, lease_at) VALUES (?, 'key', 'hash', 201, ?, 1, 1)")
        .bind(&owner).bind(format!(r#"{{"id":"{id}"}}"#)).execute(&pool).await.unwrap();
    assert!(matches!(
        delete_ended_booking_rows(&pool, &owner, std::slice::from_ref(&id)).await,
        Err(DeleteEndedError::PendingSideEffects)
    ));
    assert!(exists(&pool, &id).await);
}

#[tokio::test]
async fn delete_ledger_aware_round_robin_ignores_unused_resource() {
    let pool = setup_test_db().await;
    let (owner, _, et) = seed_test_data(&pool).await;

    let id = insert_v1_booking(
        &pool,
        &et,
        "round-robin@example.com",
        Utc::now() + Duration::days(1),
        30,
        "cancelled",
        &[],
    )
    .await;

    let uid: String = sqlx::query_scalar("SELECT uid FROM bookings WHERE id = ?")
        .bind(&id)
        .fetch_one(&pool)
        .await
        .unwrap();

    sqlx::query(
        "INSERT INTO resources (id, name, feed_url, caldav_url)
         VALUES
         ('room-a', 'Room A', 'https://example.com/a.ics',
          'https://example.com/caldav/a'),
         ('room-b', 'Room B', 'https://example.com/b.ics',
          'https://example.com/caldav/b')",
    )
    .execute(&pool)
    .await
    .unwrap();

    sqlx::query(
        "UPDATE event_types SET resource_scheduling_mode = 'round_robin'
         WHERE id = ?",
    )
    .bind(&et)
    .execute(&pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO event_type_resources (event_type_id, resource_id)
         VALUES (?, 'room-a'), (?, 'room-b')",
    )
    .bind(&et)
    .bind(&et)
    .execute(&pool)
    .await
    .unwrap();

    sqlx::query(
        "UPDATE bookings
         SET resource_release_version = 1,
             assigned_resource_id = 'room-a'
         WHERE id = ?",
    )
    .bind(&id)
    .execute(&pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO booking_resource_releases
         (booking_uid, resource_id, released_at)
         VALUES (?, 'room-a', datetime('now'))",
    )
    .bind(&uid)
    .execute(&pool)
    .await
    .unwrap();

    delete_ended_booking_rows(&pool, &owner, std::slice::from_ref(&id))
        .await
        .unwrap();

    assert!(!exists(&pool, &id).await);
}

#[tokio::test]
async fn delete_ledger_aware_declined_booking_without_reservation() {
    let pool = setup_test_db().await;
    let (owner, _, et) = seed_test_data(&pool).await;

    let id = insert_v1_booking(
        &pool,
        &et,
        "declined@example.com",
        Utc::now() + Duration::days(1),
        30,
        "declined",
        &[],
    )
    .await;

    sqlx::query(
        "INSERT INTO resources (id, name, feed_url, caldav_url)
         VALUES ('room', 'Room', 'https://example.com/feed.ics',
                 'https://example.com/caldav')",
    )
    .execute(&pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO event_type_resources (event_type_id, resource_id)
         VALUES (?, 'room')",
    )
    .bind(&et)
    .execute(&pool)
    .await
    .unwrap();

    sqlx::query("UPDATE bookings SET resource_release_version = 1 WHERE id = ?")
        .bind(&id)
        .execute(&pool)
        .await
        .unwrap();

    delete_ended_booking_rows(&pool, &owner, std::slice::from_ref(&id))
        .await
        .unwrap();

    assert!(!exists(&pool, &id).await);
}

#[tokio::test]
async fn delete_ledger_aware_pending_detached_resource_blocks_bulk_delete() {
    let pool = setup_test_db().await;
    let (owner, _, et) = seed_test_data(&pool).await;
    let now = Utc::now() + Duration::days(1);

    let safe = insert_v1_booking(&pool, &et, "safe@example.com", now, 30, "declined", &[]).await;

    let blocked =
        insert_v1_booking(&pool, &et, "blocked@example.com", now, 30, "cancelled", &[]).await;

    sqlx::query(
        "UPDATE bookings SET resource_release_version = 1
         WHERE id IN (?, ?)",
    )
    .bind(&safe)
    .bind(&blocked)
    .execute(&pool)
    .await
    .unwrap();

    let uid: String = sqlx::query_scalar("SELECT uid FROM bookings WHERE id = ?")
        .bind(&blocked)
        .fetch_one(&pool)
        .await
        .unwrap();

    sqlx::query(
        "INSERT INTO resources (id, name, feed_url, caldav_url)
         VALUES ('detached', 'Detached Room',
                 'https://example.com/feed.ics',
                 'https://example.com/caldav')",
    )
    .execute(&pool)
    .await
    .unwrap();

    // No event_type_resources association: the resource was detached.
    sqlx::query(
        "INSERT INTO booking_resource_releases
         (booking_uid, resource_id, released_at)
         VALUES (?, 'detached', NULL)",
    )
    .bind(&uid)
    .execute(&pool)
    .await
    .unwrap();

    let ids = vec![safe.clone(), blocked.clone()];

    assert!(matches!(
        delete_ended_booking_rows(&pool, &owner, &ids).await,
        Err(DeleteEndedError::PendingSideEffects)
    ));

    assert!(exists(&pool, &safe).await);
    assert!(exists(&pool, &blocked).await);

    sqlx::query(
        "UPDATE booking_resource_releases
         SET released_at = datetime('now')
         WHERE booking_uid = ?",
    )
    .bind(&uid)
    .execute(&pool)
    .await
    .unwrap();

    delete_ended_booking_rows(&pool, &owner, &ids)
        .await
        .unwrap();

    assert!(!exists(&pool, &safe).await);
    assert!(!exists(&pool, &blocked).await);
}

#[tokio::test]
async fn resource_push_without_credentials_preserves_release_ledger() {
    let pool = setup_test_db().await;
    let (_, _, et) = seed_test_data(&pool).await;

    let id = insert_v1_booking(
        &pool,
        &et,
        "guest@example.com",
        Utc::now() + Duration::days(1),
        30,
        "confirmed",
        &[],
    )
    .await;

    let uid: String = sqlx::query_scalar("SELECT uid FROM bookings WHERE id = ?")
        .bind(&id)
        .fetch_one(&pool)
        .await
        .unwrap();

    sqlx::query("UPDATE users SET lend_resource_write = 0")
        .execute(&pool)
        .await
        .unwrap();

    sqlx::query(
        "INSERT INTO resources (id, name, feed_url, caldav_url)
         VALUES ('room', 'Room',
                 'https://example.invalid/feed.ics',
                 'https://example.invalid/dav/')",
    )
    .execute(&pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO event_type_resources (event_type_id, resource_id)
         VALUES (?, 'room')",
    )
    .bind(&et)
    .execute(&pool)
    .await
    .unwrap();

    let details = crate::email::BookingDetails {
        utc_times: None,
        event_title: "Test meeting".into(),
        date: "2027-01-15".into(),
        start_time: "10:00".into(),
        end_time: "10:30".into(),
        guest_name: "Guest".into(),
        guest_email: "guest@example.com".into(),
        guest_timezone: "UTC".into(),
        host_name: "Host".into(),
        host_email: "host@example.com".into(),
        uid: uid.clone(),
        notes: None,
        guest_phone: None,
        location: None,
        reminder_minutes: None,
        additional_attendees: vec![],
        guest_language: None,
        host_language: None,
        host_timezone: "UTC".into(),
        resource_name: Some("Room".into()),
        sequence: 0,
        attendee_languages: vec![],
        guest_footer: None,
        answers: vec![],
    };

    let key = [0u8; 32];

    // No credentials and no previous reservation.
    crate::web::calendar_push::resource_push_booking(&pool, &key, &uid, &details).await;

    let row: Option<Option<String>> = sqlx::query_scalar(
        "SELECT released_at FROM booking_resource_releases
         WHERE booking_uid = ? AND resource_id = 'room'",
    )
    .bind(&uid)
    .fetch_optional(&pool)
    .await
    .unwrap();

    assert_eq!(row, None);

    // An earlier uncertain write must remain tracked.
    sqlx::query(
        "INSERT INTO booking_resource_releases
         (booking_uid, resource_id, released_at)
         VALUES (?, 'room', NULL)",
    )
    .bind(&uid)
    .execute(&pool)
    .await
    .unwrap();

    crate::web::calendar_push::resource_push_booking(&pool, &key, &uid, &details).await;

    let row: Option<Option<String>> = sqlx::query_scalar(
        "SELECT released_at FROM booking_resource_releases
         WHERE booking_uid = ? AND resource_id = 'room'",
    )
    .bind(&uid)
    .fetch_optional(&pool)
    .await
    .unwrap();

    assert_eq!(row, Some(None));

    // A previous successful release must not become pending again.
    let released = "2026-12-01 10:00:00";

    sqlx::query(
        "UPDATE booking_resource_releases SET released_at = ?
         WHERE booking_uid = ? AND resource_id = 'room'",
    )
    .bind(released)
    .bind(&uid)
    .execute(&pool)
    .await
    .unwrap();

    crate::web::calendar_push::resource_push_booking(&pool, &key, &uid, &details).await;

    let row: Option<Option<String>> = sqlx::query_scalar(
        "SELECT released_at FROM booking_resource_releases
         WHERE booking_uid = ? AND resource_id = 'room'",
    )
    .bind(&uid)
    .fetch_optional(&pool)
    .await
    .unwrap();

    assert_eq!(row, Some(Some(released.to_string())));
}

#[tokio::test]
async fn resource_release_cache_failure_keeps_detached_release_retryable() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let pool = setup_test_db().await;
    let (owner, _, et) = seed_test_data(&pool).await;

    let id = insert_v1_booking(
        &pool,
        &et,
        "guest@example.com",
        Utc::now() + Duration::days(1),
        30,
        "cancelled",
        &[],
    )
    .await;

    let uid: String = sqlx::query_scalar("SELECT uid FROM bookings WHERE id = ?")
        .bind(&id)
        .fetch_one(&pool)
        .await
        .unwrap();

    let hits = std::sync::Arc::new(AtomicUsize::new(0));
    let seen = hits.clone();

    let app = axum::Router::new().fallback(move |method: axum::http::Method| {
        let seen = seen.clone();
        async move {
            if method == axum::http::Method::DELETE {
                let previous = seen.fetch_add(1, Ordering::SeqCst);
                if previous == 0 {
                    axum::http::StatusCode::NO_CONTENT
                } else {
                    axum::http::StatusCode::NOT_FOUND
                }
            } else {
                axum::http::StatusCode::METHOD_NOT_ALLOWED
            }
        }
    });

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();

    let url = format!("http://{}/dav/", listener.local_addr().unwrap());

    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let key = [0u8; 32];
    let password = crate::crypto::encrypt_password(&key, "test-password").unwrap();

    sqlx::query(
        "INSERT INTO resources
         (id, name, feed_url, caldav_url,
          caldav_username, caldav_password)
         VALUES ('room', 'Detached room',
                 'https://example.invalid/feed.ics',
                 ?, 'service', ?)",
    )
    .bind(&url)
    .bind(&password)
    .execute(&pool)
    .await
    .unwrap();

    // The resource is deliberately no longer attached to the event type.
    sqlx::query(
        "UPDATE bookings SET resource_release_version = 1
         WHERE id = ?",
    )
    .bind(&id)
    .execute(&pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO booking_resource_releases
         (booking_uid, resource_id, released_at)
         VALUES (?, 'room', NULL)",
    )
    .bind(&uid)
    .execute(&pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO resource_events
         (id, resource_id, uid, start_at, end_at)
         VALUES ('event', 'room', ?,
                 '20270115T100000', '20270115T103000')",
    )
    .bind(&uid)
    .execute(&pool)
    .await
    .unwrap();

    // Force the local cache deletion to fail after remote success.
    sqlx::query(
        "CREATE TRIGGER test_fail_resource_cleanup
         BEFORE DELETE ON resource_events
         BEGIN
             SELECT RAISE(ABORT, 'simulated cache cleanup failure');
         END",
    )
    .execute(&pool)
    .await
    .unwrap();

    crate::web::resource_delete_booking(&pool, &key, &uid).await;

    assert_eq!(hits.load(Ordering::SeqCst), 1);

    let released: Option<String> = sqlx::query_scalar(
        "SELECT released_at FROM booking_resource_releases
         WHERE booking_uid = ? AND resource_id = 'room'",
    )
    .bind(&uid)
    .fetch_one(&pool)
    .await
    .unwrap();

    assert_eq!(released, None);

    let cached: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM resource_events WHERE uid = ?")
        .bind(&uid)
        .fetch_one(&pool)
        .await
        .unwrap();

    assert_eq!(cached, 1);

    assert!(matches!(
        delete_ended_booking_rows(&pool, &owner, std::slice::from_ref(&id)).await,
        Err(DeleteEndedError::PendingSideEffects)
    ));

    sqlx::query("DROP TRIGGER test_fail_resource_cleanup")
        .execute(&pool)
        .await
        .unwrap();

    // The remote event is already gone (404), but cleanup must retry.
    crate::web::resource_delete_booking(&pool, &key, &uid).await;

    assert_eq!(hits.load(Ordering::SeqCst), 2);

    let released: Option<String> = sqlx::query_scalar(
        "SELECT released_at FROM booking_resource_releases
         WHERE booking_uid = ? AND resource_id = 'room'",
    )
    .bind(&uid)
    .fetch_one(&pool)
    .await
    .unwrap();

    assert!(released.is_some());

    let cached: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM resource_events WHERE uid = ?")
        .bind(&uid)
        .fetch_one(&pool)
        .await
        .unwrap();

    assert_eq!(cached, 0);

    delete_ended_booking_rows(&pool, &owner, std::slice::from_ref(&id))
        .await
        .unwrap();

    assert!(!exists(&pool, &id).await);

    server.abort();
}

#[tokio::test]
async fn resource_release_waits_for_inflight_push() {
    use std::sync::{Arc, Mutex};
    use tokio::sync::Notify;

    let pool = setup_test_db().await;
    let (owner, _, et) = seed_test_data(&pool).await;

    let id = insert_v1_booking(
        &pool,
        &et,
        "guest@example.com",
        Utc::now() + Duration::days(1),
        30,
        "confirmed",
        &[],
    )
    .await;

    let uid: String = sqlx::query_scalar("SELECT uid FROM bookings WHERE id = ?")
        .bind(&id)
        .fetch_one(&pool)
        .await
        .unwrap();

    let started = Arc::new(Notify::new());
    let finish_put = Arc::new(Notify::new());
    let operations = Arc::new(Mutex::new(Vec::new()));

    let handler_started = started.clone();
    let handler_finish = finish_put.clone();
    let handler_operations = operations.clone();

    let app = axum::Router::new().fallback(move |method: axum::http::Method| {
        let started = handler_started.clone();
        let finish = handler_finish.clone();
        let operations = handler_operations.clone();

        async move {
            match method {
                axum::http::Method::PUT => {
                    started.notify_one();
                    finish.notified().await;
                    operations.lock().unwrap().push("PUT");
                    axum::http::StatusCode::CREATED
                }
                axum::http::Method::DELETE => {
                    operations.lock().unwrap().push("DELETE");
                    axum::http::StatusCode::NO_CONTENT
                }
                _ => axum::http::StatusCode::METHOD_NOT_ALLOWED,
            }
        }
    });

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();

    let url = format!("http://{}/dav/", listener.local_addr().unwrap());

    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let key = [0u8; 32];
    let password = crate::crypto::encrypt_password(&key, "test-password").unwrap();

    sqlx::query(
        "INSERT INTO resources
         (id, name, feed_url, caldav_url,
          caldav_username, caldav_password)
         VALUES ('room', 'Room',
                 'https://example.invalid/feed.ics',
                 ?, 'service', ?)",
    )
    .bind(&url)
    .bind(&password)
    .execute(&pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO event_type_resources (event_type_id, resource_id)
         VALUES (?, 'room')",
    )
    .bind(&et)
    .execute(&pool)
    .await
    .unwrap();

    sqlx::query("UPDATE bookings SET resource_release_version = 1 WHERE id = ?")
        .bind(&id)
        .execute(&pool)
        .await
        .unwrap();

    let details = crate::email::BookingDetails {
        uid: uid.clone(),
        event_title: "Test meeting".into(),
        date: "2027-01-15".into(),
        start_time: "10:00".into(),
        end_time: "10:30".into(),
        guest_name: "Guest".into(),
        guest_email: "guest@example.com".into(),
        guest_timezone: "UTC".into(),
        host_name: "Host".into(),
        host_email: "host@example.com".into(),
        host_timezone: "UTC".into(),
        guest_footer: None,
        answers: vec![],
        ..Default::default()
    };

    let push = crate::web::calendar_push::resource_push_booking(&pool, &key, &uid, &details);

    let cancel_and_release = async {
        started.notified().await;

        sqlx::query("UPDATE bookings SET status = 'cancelled' WHERE id = ?")
            .bind(&id)
            .execute(&pool)
            .await
            .unwrap();

        let release = crate::web::resource_delete_booking(&pool, &key, &uid);

        tokio::pin!(release);

        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(100), release.as_mut(),)
                .await
                .is_err(),
            "release must wait for the in-flight reservation"
        );

        assert!(operations.lock().unwrap().is_empty());

        finish_put.notify_one();
        release.await;
    };

    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(push, cancel_and_release);
    })
    .await
    .expect("concurrent resource operations must finish");

    assert_eq!(*operations.lock().unwrap(), vec!["PUT", "DELETE"]);

    let released: Option<String> = sqlx::query_scalar(
        "SELECT released_at FROM booking_resource_releases
         WHERE booking_uid = ? AND resource_id = 'room'",
    )
    .bind(&uid)
    .fetch_one(&pool)
    .await
    .unwrap();

    assert!(released.is_some());

    // A delayed push must not recreate a cancelled booking's event.
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        crate::web::calendar_push::resource_push_booking(&pool, &key, &uid, &details),
    )
    .await
    .expect("late push must be skipped");

    assert_eq!(*operations.lock().unwrap(), vec!["PUT", "DELETE"]);

    delete_ended_booking_rows(&pool, &owner, std::slice::from_ref(&id))
        .await
        .unwrap();

    assert!(!exists(&pool, &id).await);

    server.abort();
}
