//! Offline-Integrationstests für [`GeminiAnalyzer`] mit `wiremock`.
//!
//! Prüft Resumable Upload, `ACTIVE`-Polling, garantiertes Cleanup (Erfolg,
//! Fehler, Teilfehler, `FAILED`-Status, Polling-Timeout und Future-Abbruch),
//! Schema-Parsing inkl. Thinking-Parts, Retry/Backoff sowie API-Key-Redaction.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use merge_tracks_core::config::PausePolicy;
use merge_tracks_core::llm::{
    AnalysisRequest, ApiKey, AudioInput, ChapterIdentification, DEFAULT_AUDIO_MIME_TYPE,
    GeminiAnalyzer, GeminiConfig, LlmAnalyzer, LlmError, RawMergeSuggestion,
    chapter_identification_response_schema, merge_suggestion_response_schema,
};
use merge_tracks_core::model::{SilenceInterval, TrackInfo};
use merge_tracks_core::snapper::{SnapperConfig, snap_proposals};
use merge_tracks_core::transcript::{ChapterEntry, ChapterKind};
use serde_json::{Value, json};
use tempfile::TempDir;
use wiremock::matchers::{header, headers, method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

const TEST_API_KEY: &str = "gm-test-secret-do-not-leak-987654";

fn test_config(base_url: String) -> GeminiConfig {
    GeminiConfig {
        base_url,
        model: "gemini-3.8-flash".to_owned(),
        request_timeout: Duration::from_secs(2),
        upload_timeout: Duration::from_secs(2),
        max_retries: 2,
        initial_backoff: Duration::from_millis(10),
        max_backoff: Duration::from_millis(50),
        poll_interval: Duration::from_millis(10),
        file_processing_timeout: Duration::from_millis(120),
    }
}

fn make_analyzer(base_url: String) -> GeminiAnalyzer {
    let key = ApiKey::new(TEST_API_KEY).expect("valid test api key");
    GeminiAnalyzer::new(key, test_config(base_url)).expect("valid analyzer")
}

fn create_temp_mp3(dir: &TempDir, name: &str) -> PathBuf {
    let file_path = dir.path().join(name);
    std::fs::write(&file_path, b"ID3-fake-mp3-audio-bytes").expect("write temp mp3");
    file_path
}

fn sample_toc() -> Vec<ChapterEntry> {
    vec![ChapterEntry {
        toc_index: 0,
        kind: ChapterKind::Chapter(58),
        chapter_number: Some(58),
        heading: "Kapitel 58".to_owned(),
        canonical_title: "Kapitel 58".to_owned(),
        subtitle: None,
        annotation: None,
        book_title: Some("Der Antichrist".to_owned()),
        part_title: None,
        track_number: 59,
        has_bonus_section: false,
        bonus_heading: None,
        alternative_count: 0,
    }]
}

fn file_json(name: &str, uri: &str, state: &str) -> Value {
    json!({
        "file": {
            "name": name,
            "uri": uri,
            "mimeType": DEFAULT_AUDIO_MIME_TYPE,
            "state": state
        }
    })
}

fn generate_response_with_parts(parts: Value, finish_reason: &str) -> Value {
    json!({
        "candidates": [{
            "content": { "parts": parts },
            "finishReason": finish_reason
        }]
    })
}

struct SequenceResponder {
    counter: AtomicUsize,
    responses: Vec<ResponseTemplate>,
}

impl SequenceResponder {
    fn new(responses: Vec<ResponseTemplate>) -> Self {
        Self {
            counter: AtomicUsize::new(0),
            responses,
        }
    }
}

impl Respond for SequenceResponder {
    fn respond(&self, _request: &Request) -> ResponseTemplate {
        let idx = self.counter.fetch_add(1, Ordering::SeqCst);
        let fallback = self.responses.len().saturating_sub(1);
        self.responses
            .get(idx)
            .or_else(|| self.responses.get(fallback))
            .cloned()
            .unwrap_or_else(|| ResponseTemplate::new(500))
    }
}

async fn mount_single_upload(
    server: &MockServer,
    remote_name: &str,
    initial_state: &str,
    upload_path: &str,
) {
    let upload_url = format!("{}{upload_path}", server.uri());
    let file_uri = format!("{}/v1beta/{remote_name}", server.uri());
    Mock::given(method("POST"))
        .and(path("/upload/v1beta/files"))
        .and(header("x-goog-api-key", TEST_API_KEY))
        .and(header("x-goog-upload-protocol", "resumable"))
        .and(header("x-goog-upload-command", "start"))
        .respond_with(
            ResponseTemplate::new(200).insert_header("x-goog-upload-url", upload_url.as_str()),
        )
        .expect(1)
        .mount(server)
        .await;

    Mock::given(method("POST"))
        .and(path(upload_path))
        .and(headers("x-goog-upload-command", vec!["upload", "finalize"]))
        .and(header("x-goog-upload-offset", "0"))
        .respond_with(ResponseTemplate::new(200).set_body_json(file_json(
            remote_name,
            &file_uri,
            initial_state,
        )))
        .expect(1)
        .mount(server)
        .await;
}

async fn mount_delete_ok(server: &MockServer, remote_name: &str) {
    Mock::given(method("DELETE"))
        .and(path(format!("/v1beta/{remote_name}")))
        .and(header("x-goog-api-key", TEST_API_KEY))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .expect(1)
        .mount(server)
        .await;
}

fn assert_no_key_in_request_urls(requests: &[Request]) {
    for req in requests {
        let url_str = req.url.as_str();
        assert!(
            !url_str.contains(TEST_API_KEY),
            "API-Key erschien in URL: {url_str}"
        );
        assert!(
            req.url.query().is_none_or(|query| !query.contains("key=")),
            "Query-Parameter 'key=' ist nicht erlaubt: {url_str}"
        );
    }
}

fn valid_chapter_json() -> Value {
    json!({
        "book_title": "Der Antichrist",
        "chapter_number": 58,
        "chapter_title": "Kapitel 58",
        "output_basename": "Der Antichrist - Kapitel 58",
        "matched_toc_index": 0,
        "reasoning": "Am Anfang von Track 1 genannt"
    })
}

fn valid_suggestion_json() -> Value {
    json!({
        "track_order": [1, 2],
        "between_track_pauses": [{
            "after_track_index": 1,
            "duration_sec": 1.5,
            "reason": "Track-Wechsel"
        }],
        "internal_splits": [{
            "track_index": 1,
            "llm_timestamp_sec": 4.2,
            "pause_duration_sec": 2.0,
            "anchor_before": "Kapitel 58.",
            "anchor_after": "Weiter geht es.",
            "reason": "Nach Kapitelansage"
        }],
        "metadata": {
            "title": "Kapitel 58",
            "album": "Der Antichrist",
            "artist": "Friedrich Nietzsche",
            "album_artist": "Friedrich Nietzsche",
            "description": "Der Antichrist - Kapitel 58",
            "track_number": 59,
            "output_filename": "Der Antichrist - Kapitel 58.mp3"
        },
        "notes": ["Alles plausibel"]
    })
}

#[tokio::test]
async fn step_a_uploads_polls_active_parses_schema_and_deletes_file() {
    let server = MockServer::start().await;
    let dir = TempDir::new().expect("tempdir");
    let mp3 = create_temp_mp3(&dir, "track1.mp3");
    let remote = "files/track-a";
    let uri = format!("{}/v1beta/{remote}", server.uri());

    mount_single_upload(&server, remote, "PROCESSING", "/upload-session/a").await;
    Mock::given(method("GET"))
        .and(path(format!("/v1beta/{remote}")))
        .and(header("x-goog-api-key", TEST_API_KEY))
        .respond_with(SequenceResponder::new(vec![
            ResponseTemplate::new(200).set_body_json(file_json(remote, &uri, "PROCESSING")),
            ResponseTemplate::new(200).set_body_json(file_json(remote, &uri, "ACTIVE")),
        ]))
        .expect(2)
        .mount(&server)
        .await;

    let response_body = generate_response_with_parts(
        json!([{ "text": valid_chapter_json().to_string() }]),
        "STOP",
    );
    Mock::given(method("POST"))
        .and(path("/v1beta/models/gemini-3.8-flash:generateContent"))
        .and(header("x-goog-api-key", TEST_API_KEY))
        .respond_with(ResponseTemplate::new(200).set_body_json(response_body))
        .expect(1)
        .mount(&server)
        .await;
    mount_delete_ok(&server, remote).await;

    let analyzer = make_analyzer(server.uri());
    let chapter: ChapterIdentification = analyzer
        .identify_chapter(&AudioInput::from_path(1, mp3), &sample_toc())
        .await
        .expect("identify_chapter should succeed");

    assert_eq!(chapter.book_title, "Der Antichrist");
    assert_eq!(chapter.chapter_number, Some(58));
    assert_eq!(chapter.matched_toc_index, Some(0));

    let received = server.received_requests().await.expect("requests");
    assert_no_key_in_request_urls(&received);
    let gen_req = received
        .iter()
        .find(|req| req.url.path().ends_with(":generateContent"))
        .expect("generateContent request");
    let gen_json: Value = serde_json::from_slice(&gen_req.body).expect("request json");
    assert_eq!(
        gen_json["generationConfig"]["responseMimeType"],
        "application/json"
    );
    assert_eq!(
        gen_json["generationConfig"]["responseSchema"],
        chapter_identification_response_schema()
    );
    assert_eq!(
        gen_json["contents"][0]["parts"][0]["fileData"]["fileUri"],
        uri
    );
    let step_a_prompt = gen_json["contents"][0]["parts"][1]["text"]
        .as_str()
        .expect("step a prompt text");
    assert!(step_a_prompt.contains("Buchtitel laut Transcript"));
    assert!(step_a_prompt.contains("Der Antichrist"));
}

fn sample_track_info(
    index: u32,
    path: PathBuf,
    duration_sec: f64,
    silence_intervals: Vec<SilenceInterval>,
) -> TrackInfo {
    TrackInfo {
        index,
        path,
        duration_sec,
        sample_rate: 44_100,
        channel_layout: "stereo".to_owned(),
        codec: Some("mp3".to_owned()),
        bitrate_bps: Some(320_000),
        silence_intervals,
    }
}

async fn mount_multitrack_upload_and_generate(server: &MockServer) {
    let upload_1 = format!("{}/upload-session/t1", server.uri());
    let upload_2 = format!("{}/upload-session/t2", server.uri());
    Mock::given(method("POST"))
        .and(path("/upload/v1beta/files"))
        .respond_with(SequenceResponder::new(vec![
            ResponseTemplate::new(200).insert_header("x-goog-upload-url", upload_1.as_str()),
            ResponseTemplate::new(200).insert_header("x-goog-upload-url", upload_2.as_str()),
        ]))
        .expect(2)
        .mount(server)
        .await;
    for (session, remote) in [
        ("/upload-session/t1", "files/t1"),
        ("/upload-session/t2", "files/t2"),
    ] {
        let uri = format!("{}/v1beta/{remote}", server.uri());
        Mock::given(method("POST"))
            .and(path(session))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(file_json(remote, &uri, "ACTIVE")),
            )
            .expect(1)
            .mount(server)
            .await;
    }
    let fenced_json = format!("```json\n{}\n```", valid_suggestion_json());
    let response_body = generate_response_with_parts(
        json!([
            { "thought": true, "text": "{\"ignored\":true}" },
            { "text": fenced_json }
        ]),
        "STOP",
    );
    Mock::given(method("POST"))
        .and(path("/v1beta/models/gemini-3.8-flash:generateContent"))
        .respond_with(ResponseTemplate::new(200).set_body_json(response_body))
        .expect(1)
        .mount(server)
        .await;
    mount_delete_ok(server, "files/t1").await;
    mount_delete_ok(server, "files/t2").await;
}

#[tokio::test]
async fn step_b_multitrack_ignores_thinking_part_snaps_and_cleans_all_files() {
    let server = MockServer::start().await;
    let dir = TempDir::new().expect("tempdir");
    mount_multitrack_upload_and_generate(&server).await;

    let silence = SilenceInterval::from_bounds(4.0, 5.0).expect("valid silence");
    let track_info_1 =
        sample_track_info(1, create_temp_mp3(&dir, "track1.mp3"), 20.0, vec![silence]);
    let track_info_2 = sample_track_info(2, create_temp_mp3(&dir, "track2.mp3"), 15.0, Vec::new());
    let request = AnalysisRequest {
        tracks: vec![
            AudioInput::from_track_info(&track_info_1),
            AudioInput::from_track_info(&track_info_2),
        ],
        rendered_prompt: "Analysiere Kapitel 58.\n\nEinzigartiger Ausschnitt.".to_owned(),
        chapter: None,
        transcript_excerpt: Some("Einzigartiger Ausschnitt.".to_owned()),
        pause_policy: PausePolicy::default(),
    };

    let suggestion: RawMergeSuggestion = make_analyzer(server.uri())
        .analyze_merge_plan(&request)
        .await
        .expect("analyze_merge_plan should succeed");
    assert_eq!(suggestion.track_order, vec![1, 2]);
    assert_eq!(suggestion.internal_splits.len(), 1);

    let snap_result = snap_proposals(
        &[track_info_1, track_info_2],
        &suggestion.internal_splits,
        &SnapperConfig::default(),
    )
    .expect("snap_proposals succeeds");
    assert_eq!(snap_result.splits.len(), 1);
    assert!((snap_result.splits[0].snapped_timestamp_sec - 4.5).abs() < 1e-9);

    let received = server.received_requests().await.expect("requests");
    assert_no_key_in_request_urls(&received);
    let gen_req = received
        .iter()
        .find(|req| req.url.path().ends_with(":generateContent"))
        .expect("generateContent request");
    let gen_json: Value = serde_json::from_slice(&gen_req.body).expect("request json");
    assert_eq!(
        gen_json["generationConfig"]["responseSchema"],
        merge_suggestion_response_schema()
    );
    let parts = gen_json["contents"][0]["parts"]
        .as_array()
        .expect("parts array");
    assert_eq!(
        parts.iter().filter(|p| p.get("fileData").is_some()).count(),
        2
    );
    let prompt_text = parts
        .last()
        .and_then(|p| p["text"].as_str())
        .expect("prompt");
    assert_eq!(prompt_text.matches("Einzigartiger Ausschnitt.").count(), 1);
}

#[tokio::test]
async fn cleanup_runs_on_generate_http_error_and_invalid_json() {
    for (label, response) in [
        (
            "http-500",
            ResponseTemplate::new(500).set_body_string("server error"),
        ),
        (
            "invalid-json",
            ResponseTemplate::new(200).set_body_json(generate_response_with_parts(
                json!([{ "text": "{broken" }]),
                "STOP",
            )),
        ),
    ] {
        let server = MockServer::start().await;
        let dir = TempDir::new().expect("tempdir");
        let mp3 = create_temp_mp3(&dir, "track1.mp3");
        let remote = format!("files/err-{label}");

        mount_single_upload(&server, &remote, "ACTIVE", "/upload-session/err").await;
        Mock::given(method("POST"))
            .and(path("/v1beta/models/gemini-3.8-flash:generateContent"))
            .respond_with(response)
            .mount(&server)
            .await;
        mount_delete_ok(&server, &remote).await;

        let mut cfg = test_config(server.uri());
        cfg.max_retries = 0;
        let analyzer =
            GeminiAnalyzer::new(ApiKey::new(TEST_API_KEY).expect("key"), cfg).expect("analyzer");
        let err = analyzer
            .identify_chapter(&AudioInput::from_path(1, mp3), &sample_toc())
            .await
            .expect_err("expected failure");
        assert!(
            matches!(
                err,
                LlmError::ApiHttpStatus { .. } | LlmError::InvalidResponse { .. }
            ),
            "unexpected error for {label}: {err:?}"
        );
    }
}

#[tokio::test]
async fn cleanup_deletes_first_file_when_second_upload_fails() {
    let server = MockServer::start().await;
    let dir = TempDir::new().expect("tempdir");
    let mp3_1 = create_temp_mp3(&dir, "track1.mp3");
    let mp3_2 = create_temp_mp3(&dir, "track2.mp3");
    let upload_1 = format!("{}/upload-session/partial-1", server.uri());

    Mock::given(method("POST"))
        .and(path("/upload/v1beta/files"))
        .respond_with(SequenceResponder::new(vec![
            ResponseTemplate::new(200).insert_header("x-goog-upload-url", upload_1.as_str()),
            ResponseTemplate::new(400).set_body_string("bad second upload"),
        ]))
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/upload-session/partial-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(file_json(
            "files/partial-1",
            &format!("{}/v1beta/files/partial-1", server.uri()),
            "ACTIVE",
        )))
        .expect(1)
        .mount(&server)
        .await;
    mount_delete_ok(&server, "files/partial-1").await;

    let request = AnalysisRequest {
        tracks: vec![
            AudioInput::from_path(1, mp3_1),
            AudioInput::from_path(2, mp3_2),
        ],
        rendered_prompt: "Analysiere".to_owned(),
        chapter: None,
        transcript_excerpt: None,
        pause_policy: PausePolicy::default(),
    };
    let analyzer = make_analyzer(server.uri());
    let err = analyzer
        .analyze_merge_plan(&request)
        .await
        .expect_err("second upload should fail");
    assert!(matches!(err, LlmError::ApiHttpStatus { status: 400, .. }));
}

#[tokio::test]
async fn cleanup_runs_on_processing_failed_and_polling_timeout() {
    // Fall 1: FAILED
    let server_fail = MockServer::start().await;
    let dir = TempDir::new().expect("tempdir");
    let mp3 = create_temp_mp3(&dir, "track1.mp3");
    mount_single_upload(
        &server_fail,
        "files/fail-state",
        "PROCESSING",
        "/upload/fail",
    )
    .await;
    Mock::given(method("GET"))
        .and(path("/v1beta/files/fail-state"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "name": "files/fail-state",
            "state": "FAILED",
            "error": { "message": format!("kaputt wegen {TEST_API_KEY}") }
        })))
        .expect(1)
        .mount(&server_fail)
        .await;
    mount_delete_ok(&server_fail, "files/fail-state").await;

    let err = make_analyzer(server_fail.uri())
        .identify_chapter(&AudioInput::from_path(1, &mp3), &sample_toc())
        .await
        .expect_err("FAILED state must error");
    assert!(matches!(err, LlmError::FileProcessingFailed { .. }));
    assert!(!err.to_string().contains(TEST_API_KEY));
    assert!(err.to_string().contains("[REDACTED]"));

    // Fall 2: Timeout
    let server_timeout = MockServer::start().await;
    let uri = format!("{}/v1beta/files/poll-timeout", server_timeout.uri());
    mount_single_upload(
        &server_timeout,
        "files/poll-timeout",
        "PROCESSING",
        "/upload/to",
    )
    .await;
    Mock::given(method("GET"))
        .and(path("/v1beta/files/poll-timeout"))
        .respond_with(ResponseTemplate::new(200).set_body_json(file_json(
            "files/poll-timeout",
            &uri,
            "PROCESSING",
        )))
        .mount(&server_timeout)
        .await;
    mount_delete_ok(&server_timeout, "files/poll-timeout").await;

    let mut cfg = test_config(server_timeout.uri());
    cfg.file_processing_timeout = Duration::from_millis(50);
    cfg.poll_interval = Duration::from_millis(15);
    let analyzer =
        GeminiAnalyzer::new(ApiKey::new(TEST_API_KEY).expect("key"), cfg).expect("analyzer");
    let err = analyzer
        .identify_chapter(&AudioInput::from_path(1, mp3), &sample_toc())
        .await
        .expect_err("polling timeout must error");
    assert!(matches!(err, LlmError::FileProcessingTimeout { .. }));
}

#[tokio::test]
async fn drop_guard_deletes_uploaded_file_when_future_is_cancelled() {
    let server = MockServer::start().await;
    let dir = TempDir::new().expect("tempdir");
    let mp3 = create_temp_mp3(&dir, "track1.mp3");
    let remote = "files/dropped-task";

    mount_single_upload(&server, remote, "ACTIVE", "/upload-session/drop").await;
    Mock::given(method("POST"))
        .and(path("/v1beta/models/gemini-3.8-flash:generateContent"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(5)))
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .and(path(format!("/v1beta/{remote}")))
        .and(header("x-goog-api-key", TEST_API_KEY))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .mount(&server)
        .await;

    let analyzer = make_analyzer(server.uri());
    let audio = AudioInput::from_path(1, mp3);
    let toc = sample_toc();
    let timed_out = tokio::time::timeout(
        Duration::from_millis(150),
        analyzer.identify_chapter(&audio, &toc),
    )
    .await;
    assert!(timed_out.is_err(), "future should have been cancelled");

    let mut deleted = false;
    for _ in 0..40 {
        let requests = server.received_requests().await.expect("requests");
        if requests
            .iter()
            .any(|req| req.method == "DELETE" && req.url.path() == format!("/v1beta/{remote}"))
        {
            deleted = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        deleted,
        "Drop-Guard muss die hochgeladene Datei nach Abbruch löschen"
    );
}

#[tokio::test]
async fn retries_on_429_and_503_but_not_on_401_or_400() {
    // 429 mit Retry-After -> 503 -> 200
    let server = MockServer::start().await;
    let dir = TempDir::new().expect("tempdir");
    let mp3 = create_temp_mp3(&dir, "track1.mp3");
    let remote = "files/retry-ok";
    mount_single_upload(&server, remote, "ACTIVE", "/upload-session/retry").await;
    let ok_body = generate_response_with_parts(
        json!([{ "text": valid_chapter_json().to_string() }]),
        "STOP",
    );
    Mock::given(method("POST"))
        .and(path("/v1beta/models/gemini-3.8-flash:generateContent"))
        .respond_with(SequenceResponder::new(vec![
            ResponseTemplate::new(429)
                .insert_header("Retry-After", "0")
                .set_body_string("rate limit"),
            ResponseTemplate::new(503).set_body_string("temporary unavailable"),
            ResponseTemplate::new(200).set_body_json(ok_body),
        ]))
        .expect(3)
        .mount(&server)
        .await;
    mount_delete_ok(&server, remote).await;

    let result = make_analyzer(server.uri())
        .identify_chapter(&AudioInput::from_path(1, &mp3), &sample_toc())
        .await;
    assert!(
        result.is_ok(),
        "retries should eventually succeed: {result:?}"
    );

    // Erschöpfte 429-Retries -> RateLimited
    let server_rl = MockServer::start().await;
    mount_single_upload(&server_rl, "files/rl", "ACTIVE", "/upload-session/rl").await;
    Mock::given(method("POST"))
        .and(path("/v1beta/models/gemini-3.8-flash:generateContent"))
        .respond_with(ResponseTemplate::new(429).set_body_string("quota exceeded"))
        .expect(3)
        .mount(&server_rl)
        .await;
    mount_delete_ok(&server_rl, "files/rl").await;

    let err = make_analyzer(server_rl.uri())
        .identify_chapter(&AudioInput::from_path(1, &mp3), &sample_toc())
        .await
        .expect_err("exhausted 429 must fail");
    assert!(matches!(err, LlmError::RateLimited { attempts: 3, .. }));

    // 401 & 400 -> kein Retry (exakt 1 Aufruf)
    for status in [401u16, 400u16] {
        let server_no_retry = MockServer::start().await;
        let remote_nr = format!("files/nr-{status}");
        mount_single_upload(&server_no_retry, &remote_nr, "ACTIVE", "/upload-session/nr").await;
        Mock::given(method("POST"))
            .and(path("/v1beta/models/gemini-3.8-flash:generateContent"))
            .respond_with(ResponseTemplate::new(status).set_body_string("client error"))
            .expect(1)
            .mount(&server_no_retry)
            .await;
        mount_delete_ok(&server_no_retry, &remote_nr).await;

        let err = make_analyzer(server_no_retry.uri())
            .identify_chapter(&AudioInput::from_path(1, &mp3), &sample_toc())
            .await
            .expect_err("4xx must fail without retry");
        assert!(matches!(err, LlmError::ApiHttpStatus { status: s, .. } if s == status));
    }
}

#[derive(Default, Clone)]
struct CapturingSubscriber {
    events: Arc<Mutex<Vec<String>>>,
}

struct MessageVisitor(String);

impl tracing::field::Visit for MessageVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn fmt::Debug) {
        self.0.push_str(&format!("{}={value:?} ", field.name()));
    }
}

impl tracing::Subscriber for CapturingSubscriber {
    fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        let mut visitor = MessageVisitor(String::new());
        event.record(&mut visitor);
        self.events
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(visitor.0);
    }

    fn enter(&self, _span: &tracing::span::Id) {}
    fn exit(&self, _span: &tracing::span::Id) {}
}

#[test]
fn api_key_never_appears_in_debug_urls_errors_or_tracing_logs() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let subscriber = CapturingSubscriber::default();
    let events = Arc::clone(&subscriber.events);

    tracing::subscriber::with_default(subscriber, || {
        rt.block_on(async {
            let server = MockServer::start().await;
            let dir = TempDir::new().expect("tempdir");
            let mp3 = create_temp_mp3(&dir, "track1.mp3");
            let analyzer = make_analyzer(server.uri());
            assert!(!format!("{analyzer:?}").contains(TEST_API_KEY));

            mount_single_upload(&server, "files/sec", "ACTIVE", "/upload-session/sec").await;
            Mock::given(method("POST"))
                .and(path("/v1beta/models/gemini-3.8-flash:generateContent"))
                .respond_with(
                    ResponseTemplate::new(403)
                        .set_body_string(format!("Zugriff verweigert für Key {TEST_API_KEY}")),
                )
                .expect(1)
                .mount(&server)
                .await;
            Mock::given(method("DELETE"))
                .and(path("/v1beta/files/sec"))
                .respond_with(ResponseTemplate::new(500))
                .expect(1)
                .mount(&server)
                .await;

            let err = analyzer
                .identify_chapter(&AudioInput::from_path(1, Path::new(&mp3)), &sample_toc())
                .await
                .expect_err("403 must fail");
            let msg = err.to_string();
            assert!(
                !msg.contains(TEST_API_KEY),
                "API-Key in Fehlermeldung: {msg}"
            );
            assert!(msg.contains("[REDACTED]"));

            let received = server.received_requests().await.expect("requests");
            assert_no_key_in_request_urls(&received);
        });
    });

    let logged = events
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    assert!(!logged.is_empty(), "erwartete mindestens ein Tracing-Event");
    for line in logged {
        assert!(!line.contains(TEST_API_KEY), "API-Key im Log: {line}");
    }
}

#[tokio::test]
async fn safety_empty_response_and_invalid_toc_index_return_domain_errors() {
    let server = MockServer::start().await;
    let dir = TempDir::new().expect("tempdir");
    let mp3 = create_temp_mp3(&dir, "track1.mp3");
    let upload_1 = format!("{}/upload-session/s1", server.uri());
    let upload_2 = format!("{}/upload-session/s2", server.uri());

    Mock::given(method("POST"))
        .and(path("/upload/v1beta/files"))
        .respond_with(SequenceResponder::new(vec![
            ResponseTemplate::new(200).insert_header("x-goog-upload-url", upload_1.as_str()),
            ResponseTemplate::new(200).insert_header("x-goog-upload-url", upload_2.as_str()),
        ]))
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/upload-session/s1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(file_json(
            "files/s1",
            &format!("{}/v1beta/files/s1", server.uri()),
            "ACTIVE",
        )))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/upload-session/s2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(file_json(
            "files/s2",
            &format!("{}/v1beta/files/s2", server.uri()),
            "ACTIVE",
        )))
        .mount(&server)
        .await;

    let bad_toc_json = json!({
        "book_title": "Der Antichrist",
        "chapter_number": 58,
        "chapter_title": "Kapitel 58",
        "output_basename": "Der Antichrist - Kapitel 58",
        "matched_toc_index": 99,
        "reasoning": "Falscher Index"
    });
    Mock::given(method("POST"))
        .and(path("/v1beta/models/gemini-3.8-flash:generateContent"))
        .respond_with(SequenceResponder::new(vec![
            ResponseTemplate::new(200)
                .set_body_json(generate_response_with_parts(json!([]), "SAFETY")),
            ResponseTemplate::new(200).set_body_json(generate_response_with_parts(
                json!([{ "text": bad_toc_json.to_string() }]),
                "STOP",
            )),
        ]))
        .expect(2)
        .mount(&server)
        .await;
    mount_delete_ok(&server, "files/s1").await;
    mount_delete_ok(&server, "files/s2").await;

    let analyzer = make_analyzer(server.uri());
    let empty_err = analyzer
        .identify_chapter(&AudioInput::from_path(1, &mp3), &sample_toc())
        .await
        .expect_err("SAFETY must fail with EmptyResponse");
    assert!(matches!(
        empty_err,
        LlmError::EmptyResponse {
            finish_reason: Some(ref r),
            ..
        } if r == "SAFETY"
    ));

    let toc_err = analyzer
        .identify_chapter(&AudioInput::from_path(1, &mp3), &sample_toc())
        .await
        .expect_err("out-of-bounds toc index must fail");
    assert!(matches!(toc_err, LlmError::InvalidResponse { .. }));
}
