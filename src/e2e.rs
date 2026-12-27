//! End-to-end integration test (task 7.1): the complete listen flow —
//! passkey login → queue materialization → stream → feedback (like +
//! skip) → next track (advance + stale rejection) — against the real
//! router with real ffmpeg fixtures and a real transcode cache.
//!
//! Shared fixtures/harness live in [`crate::testkit`].

#[cfg(test)]
mod tests {
    use crate::testkit::*;
    use axum::http::StatusCode;
    use serde_json::json;

    #[tokio::test]
    async fn login_queue_stream_feedback_next_track_flow() {
        let c = ctx().await;

        // --- library: three playable fixture tracks (distinct artists) ---
        let root = c.dir.join("music");
        std::fs::create_dir_all(&root).unwrap();
        for (i, title) in ["First", "Second", "Third"].iter().enumerate() {
            seed_playable_track(
                &c.pool,
                &root,
                &format!("t{i}"),
                &format!("s{i}"),
                &format!("track{i}.flac"),
                title,
                &format!("Artist {i}"),
                3,
            )
            .await;
        }
        let user_id = crate::auth::create_user(&c.pool, "kim", "user")
            .await
            .unwrap();

        // --- login part 1: enrollment (registration ceremony, ends in a
        // session — Decision 8) ---
        let (token, _) = crate::auth::issue_enrollment_token(&c.pool, &user_id)
            .await
            .unwrap();
        let (status, value, _) = post_json(
            &c.app,
            "/api/auth/webauthn/register/options",
            json!({ "token": token }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "register options: {value}");
        let ceremony_id = value["ceremonyId"].as_str().unwrap().to_string();
        let challenge = challenge_from_options(&value);
        let key = test_signing_key();
        let (cred_id, credential) = registration_fixture(&challenge, &key);
        let (status, value, cookie) = post_json(
            &c.app,
            "/api/auth/webauthn/register/verify",
            json!({ "ceremonyId": ceremony_id, "credential": credential }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "register verify: {value}");
        let enroll_cookie = session_id_from_cookie(
            &cookie.expect("enrollment ends in a session"),
        );
        let (status, _, _) =
            request(&c.app, "GET", "/api/me", Some(&enroll_cookie), None, None).await;
        assert_eq!(status, StatusCode::OK, "enrollment session works");

        // Logout kills the enrollment session.
        let (status, _, _) = request(
            &c.app,
            "POST",
            "/api/auth/logout",
            Some(&enroll_cookie),
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _, _) =
            request(&c.app, "GET", "/api/me", Some(&enroll_cookie), None, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "session revoked by logout");

        // --- login part 2: assertion login (the PWA flow) ---
        let (status, value, _) = post_json(
            &c.app,
            "/api/auth/webauthn/login/options",
            json!({ "login": "kim" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "login options: {value}");
        let ceremony_id = value["ceremonyId"].as_str().unwrap().to_string();
        let challenge = challenge_from_options(&value);
        let credential = assertion_fixture(&challenge, &cred_id, &key, 1);
        let (status, value, cookie) = post_json(
            &c.app,
            "/api/auth/webauthn/login/verify",
            json!({ "ceremonyId": ceremony_id, "credential": credential }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "login verify: {value}");
        assert_eq!(value["login"], json!("kim"));
        let cookie = session_id_from_cookie(&cookie.expect("login establishes a session"));

        // Protected endpoints require the session.
        let (status, _, _) =
            request(&c.app, "GET", "/api/me/queue", None, None, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // --- queue: cold-start materialization ---
        let (status, headers, bytes) =
            request(&c.app, "GET", "/api/me/queue", Some(&cookie), None, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            headers.get("cache-control").and_then(|v| v.to_str().ok()),
            Some("no-store"),
        );
        let q = json_of(&bytes);
        let head_a = q["nowPlaying"]["trackId"]
            .as_str()
            .expect("cold-start nowPlaying")
            .to_string();
        let upcoming: Vec<String> = q["upcoming"]
            .as_array()
            .unwrap()
            .iter()
            .map(|u| u["trackId"].as_str().unwrap().to_string())
            .collect();
        assert!(!upcoming.is_empty(), "cold-start queue: {q}");
        assert!(!upcoming.contains(&head_a), "head not in upcoming: {q}");

        // --- stream: playable audio + Range support on the head ---
        let uri = format!("/api/stream/{head_a}");
        let (status, headers, body) =
            request(&c.app, "GET", &uri, Some(&cookie), None, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            headers.get("accept-ranges").and_then(|v| v.to_str().ok()),
            Some("bytes"),
        );
        assert_eq!(
            headers
                .get("content-length")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<usize>().ok()),
            Some(body.len()),
            "exact Content-Length",
        );
        assert_eq!(
            headers.get("cache-control").and_then(|v| v.to_str().ok()),
            Some("no-store"),
        );
        // Playable: ffprobe the served bytes (Opus is the default ladder).
        let probe = c.dir.join("served-head.ogg");
        std::fs::write(&probe, &body).unwrap();
        assert_eq!(ffprobe_field(&probe, "stream=codec_name"), "opus");

        // Range/seek against the cached whole file.
        let (status, headers, partial) = request(
            &c.app,
            "GET",
            &uri,
            Some(&cookie),
            None,
            Some("bytes=0-99"),
        )
        .await;
        assert_eq!(status, StatusCode::PARTIAL_CONTENT);
        assert_eq!(partial.len(), 100);
        assert!(
            headers
                .get("content-range")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .starts_with("bytes 0-99/"),
            "exact Content-Range"
        );

        // --- feedback: like, then skip with listen context ---
        let ts = crate::auth::now_ms_public();
        let like_event = uuid::Uuid::new_v4().to_string();
        let (status, value) = post_json_cookie(
            &c.app,
            "/api/me/feedback",
            &cookie,
            json!({
                "eventId": like_event,
                "clientTimestamp": ts,
                "trackId": head_a,
                "type": "like",
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "like: {value}");
        assert_eq!(value["recorded"], json!(true));

        let (status, value) = post_json_cookie(
            &c.app,
            "/api/me/feedback",
            &cookie,
            json!({
                "eventId": uuid::Uuid::new_v4().to_string(),
                "clientTimestamp": ts + 1,
                "trackId": head_a,
                "type": "skip",
                "listenedPositionMs": 1000,
                "durationMs": 3000,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "skip: {value}");

        // The skip hook evicts the head, promotes the next and refills.
        let (status, _, bytes) =
            request(&c.app, "GET", "/api/me/queue", Some(&cookie), None, None).await;
        assert_eq!(status, StatusCode::OK);
        let q2 = json_of(&bytes);
        let head_b = q2["nowPlaying"]["trackId"]
            .as_str()
            .expect("promoted head")
            .to_string();
        assert_ne!(head_b, head_a, "skip moves the queue on: {q2}");
        assert!(
            !q2["upcoming"]
                .as_array()
                .unwrap()
                .iter()
                .any(|u| u["trackId"] == json!(head_a)),
            "skipped track evicted from the queue: {q2}"
        );

        // UUID dedupe: replaying the like is a no-op.
        let (status, value) = post_json_cookie(
            &c.app,
            "/api/me/feedback",
            &cookie,
            json!({
                "eventId": like_event,
                "clientTimestamp": ts,
                "trackId": head_a,
                "type": "like",
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "like replay: {value}");
        assert_eq!(
            value["recorded"],
            json!(false),
            "dedupe by client event UUID"
        );

        // --- next track: stream the new head, then advance (completed) ---
        let uri_b = format!("/api/stream/{head_b}");
        let (status, _, body_b) =
            request(&c.app, "GET", &uri_b, Some(&cookie), None, None).await;
        assert_eq!(status, StatusCode::OK);
        assert!(!body_b.is_empty(), "promoted head streams");

        let (status, value) = post_json_cookie(
            &c.app,
            "/api/me/queue/advance",
            &cookie,
            json!({
                "eventId": uuid::Uuid::new_v4().to_string(),
                "clientTimestamp": crate::auth::now_ms_public(),
                "trackId": head_b,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "advance: {value}");
        assert!(
            value["nowPlaying"]["trackId"].as_str().is_some(),
            "advance promotes a next track: {value}"
        );

        // Stale advance (a lagging second device): 409, client refetches.
        let (status, value) = post_json_cookie(
            &c.app,
            "/api/me/queue/advance",
            &cookie,
            json!({
                "eventId": uuid::Uuid::new_v4().to_string(),
                "clientTimestamp": crate::auth::now_ms_public(),
                "trackId": head_a,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "stale advance: {value}");

        // --- persistence: the flow left the right records ---
        let likes: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM feedback_events WHERE user_id = ? AND type = 'like'",
        )
        .bind(&user_id)
        .fetch_one(&c.pool)
        .await
        .unwrap();
        assert_eq!(likes.0, 1, "one like despite the replay");
        let skip_row: (Option<i64>, Option<i64>) = sqlx::query_as(
            "SELECT listened_position_ms, duration_ms FROM feedback_events \
             WHERE user_id = ? AND type = 'skip'",
        )
        .bind(&user_id)
        .fetch_one(&c.pool)
        .await
        .unwrap();
        assert_eq!(skip_row, (Some(1000), Some(3000)), "skip context kept");
        // play_history: the skip outcome and the completed advance, in order.
        let kinds: Vec<(String,)> = sqlx::query_as(
            "SELECT kind FROM play_history WHERE user_id = ? ORDER BY event_ts",
        )
        .bind(&user_id)
        .fetch_all(&c.pool)
        .await
        .unwrap();
        assert_eq!(
            kinds.iter().map(|k| k.0.as_str()).collect::<Vec<_>>(),
            vec!["skip", "completed"],
            "playback outcomes recorded"
        );
        // The append-only selection log recorded the cold-start picks.
        let picks: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM selection_events WHERE user_id = ?",
        )
        .bind(&user_id)
        .fetch_one(&c.pool)
        .await
        .unwrap();
        assert!(picks.0 >= 3, "selection log recorded the picks: {}", picks.0);

        std::fs::remove_dir_all(&c.dir).ok();
    }
}