//! Responses `input_audio`: the `audio_url` data URL (what Codex sends and
//! OpenAI documents) and `file_id` forms. The writer sends audio as an
//! `audio_url`, the scan counts its bytes and pins its file ids, and the
//! parser reads what the scan leaves unmarked, no more and no less. Audio a
//! translation cannot hold (a remote URL, raw PCM, a file id) and audio in
//! a tool result reach same-dialect passthrough only, as sent.

mod common;

use axum::Router;
use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use common::*;
use pill_router_core::{ApiDialect, OAuthCredential, SubscriptionProvider};
use pill_router_proxy::dialect::{
    BuildError, MediaShape, build_request, parse_request, scan_media,
};
use pill_router_proxy::{ContentPart, FileProvider, MediaKind, MediaSource};
use serde_json::{Value, json};

const C: ApiDialect = ApiDialect::OpenaiChat;
const R: ApiDialect = ApiDialect::OpenaiResponses;
const G: ApiDialect = ApiDialect::GeminiNative;

const MODEL: &str = "audio-model";
/// 16 base64 characters: 12 bytes, `RIFF$\0\0\0WAVE`.
const WAV: &str = "UklGRiQAAABXQVZF";
const MP3: &str = "SUQzBAAAAAAAAAAA";

fn audio_url(url: &str) -> Value {
    json!({"type": "input_audio", "audio_url": url})
}

fn wav_url() -> String {
    format!("data:audio/wav;base64,{WAV}")
}

/// A Responses body with `part` in a user message.
fn user(part: &Value) -> Value {
    json!({"model": MODEL, "input": [
        {"role": "user", "content": [part, {"type": "input_text", "text": "q"}]}]})
}

/// Responses bodies with `part` in the output of a function call and of a
/// custom tool call.
fn tool_outputs(part: &Value) -> [Value; 2] {
    [
        json!({"model": MODEL, "input": [
            {"role": "user", "content": "q"},
            {"type": "function_call", "call_id": "c1", "name": "f", "arguments": "{}"},
            {"type": "function_call_output", "call_id": "c1", "output": [part]}]}),
        json!({"model": MODEL, "input": [
            {"role": "user", "content": "q"},
            {"type": "custom_tool_call", "call_id": "c1", "name": "exec", "input": "x"},
            {"type": "custom_tool_call_output", "call_id": "c1", "output": [part]}]}),
    ]
}

fn scan(body: &Value) -> MediaShape {
    let got = scan_media(R, body);
    assert_eq!(got.kinds.names(), vec!["audio"], "{body}");
    got
}

/// The one media part of `body`, parsed.
fn parsed(body: &Value) -> MediaSource {
    let req = parse_request(R, body).unwrap();
    let mut media = req
        .messages
        .iter()
        .flat_map(|m| &m.content)
        .filter_map(|p| {
            let ContentPart::Media { kind, source, .. } = p else {
                return None;
            };
            assert_eq!(*kind, MediaKind::Audio, "{body}");
            Some(source.clone())
        });
    let got = media.next().expect("a media part");
    assert!(media.next().is_none(), "{body}");
    got
}

fn inline(media_type: &str, data: &str) -> MediaSource {
    MediaSource::Base64 {
        media_type: media_type.into(),
        data: data.into(),
    }
}

/// Parts the parser has no canonical form for, and whether each holds a
/// file id the upstream would read.
fn unreadable() -> Vec<(Value, bool)> {
    let pcm = format!("data:audio/pcm;base64,{WAV}");
    let id = |mut part: Value| {
        part["file_id"] = json!("file-1");
        part
    };
    let headerless = |media_type: &str| audio_url(&format!("data:{media_type};base64,{WAV}"));
    let data = json!({"data": WAV, "format": "wav"});
    vec![
        (json!({"type": "input_audio"}), false),
        (audio_url(""), false),
        (audio_url("  "), false),
        (json!({"type": "input_audio", "audio_url": null}), false),
        (json!({"type": "input_audio", "audio_url": 7}), false),
        (audio_url("https://x.test/a.wav"), false),
        (audio_url("data:audio/wav;base64,"), false),
        (audio_url("data:audio/wav,abc"), false),
        (audio_url("data:;base64,AAAAAAAAAAAAAAAA"), false),
        (audio_url("data:image/png;base64,iVBORw0KGgo="), false),
        // Raw PCM needs a sample rate the canonical form cannot hold.
        (audio_url(&pcm), false),
        (headerless("audio/x-pcm"), false),
        (headerless("audio/pcm16"), false),
        (headerless("audio/L8"), false),
        (headerless("audio/L16;rate=16000"), false),
        (headerless("audio/L24"), false),
        (headerless("audio/basic"), false),
        (headerless("audio/PCMU"), false),
        (headerless("audio/PCMA"), false),
        (headerless("audio/mulaw"), false),
        (headerless("audio/alaw"), false),
        (
            json!({"type": "input_audio", "audio_url": pcm,
                "format": {"type": "audio/pcm", "sample_rate": 16000}}),
            false,
        ),
        // A `format` that contradicts the data URL.
        (
            json!({"type": "input_audio", "audio_url": wav_url(),
                "format": {"type": "audio/pcm", "sample_rate": 16000}}),
            false,
        ),
        // An `audio_url` that cannot be read is not passed over for `data`.
        (
            json!({"type": "input_audio", "audio_url": "https://x.test/a.wav",
                "input_audio": data}),
            false,
        ),
        // File ids: alone, beside a URL no upstream reads, beside `data`.
        (id(json!({"type": "input_audio"})), true),
        (id(audio_url("")), true),
        (id(audio_url("https://x.test/a.wav")), true),
        (id(audio_url("data:audio/wav;base64,")), true),
        (id(audio_url("data:audio/wav,notbase64")), true),
        (id(audio_url("data:image/png;base64,iVBORw0KGgo=")), true),
        (id(audio_url("data:;base64,AAAAAAAAAAAAAAAA")), true),
        // Beside a URL the upstream does read, the id pins nothing.
        (id(audio_url(&pcm)), false),
        (
            id(json!({"type": "input_audio", "audio_url": wav_url(),
                "format": {"type": "audio/pcm", "sample_rate": 16000}})),
            false,
        ),
        // A blank id names no file.
        (json!({"type": "input_audio", "file_id": ""}), false),
        (json!({"type": "input_audio", "file_id": "  "}), false),
        (
            id(json!({"type": "input_audio", "input_audio": data})),
            true,
        ),
    ]
}

// ---------------------------------------------------------------- dialect

#[test]
fn an_audio_data_url_is_read_and_counted() {
    for (part, media_type, data) in [
        (audio_url(&wav_url()), "audio/wav", WAV),
        (
            audio_url(&format!("data:audio/mpeg;base64,{MP3}")),
            "audio/mpeg",
            MP3,
        ),
        // Any case, parameters, padding whitespace and no type at all.
        (
            audio_url(&format!("DATA:Audio/WAV;x=1;BASE64, {WAV} ")),
            "audio/wav",
            WAV,
        ),
        (audio_url(&format!("data:;base64,{WAV}")), "audio/wav", WAV),
        // A container's `format` may be given, null or left out.
        (
            json!({"type": "input_audio", "audio_url": wav_url(), "format": {"type": "audio/wav"}}),
            "audio/wav",
            WAV,
        ),
        (
            json!({"type": "input_audio", "audio_url": wav_url(), "format": null, "file_id": null}),
            "audio/wav",
            WAV,
        ),
        // The older shape is still read, a blank `audio_url` beside it too.
        (
            json!({"type": "input_audio", "input_audio": {"data": MP3, "format": "mp3"}}),
            "audio/mpeg",
            MP3,
        ),
        (
            json!({"type": "input_audio", "audio_url": "",
                "input_audio": {"data": WAV, "format": "wav"}}),
            "audio/wav",
            WAV,
        ),
        // So is one beside a blank file id, which names no file to pin.
        (
            json!({"type": "input_audio", "file_id": "",
                "input_audio": {"data": WAV, "format": "wav"}}),
            "audio/wav",
            WAV,
        ),
        (
            json!({"type": "input_audio", "file_id": "  ", "audio_url": "",
                "input_audio": {"data": WAV, "format": "wav"}}),
            "audio/wav",
            WAV,
        ),
    ] {
        let bare = json!({"model": MODEL, "input": [part]});
        for body in [user(&part), bare] {
            let got = scan(&body);
            assert!(!got.passthrough_only(), "{body}");
            assert!(got.file_ids.is_empty(), "{body}");
            assert_eq!(parsed(&body), inline(media_type, data), "{body}");
        }
    }
    assert_eq!(scan(&user(&audio_url(&wav_url()))).inline_bytes, 12);
    // Both forms in one part travel in the body: both count.
    let both = json!({"type": "input_audio", "audio_url": wav_url(),
        "input_audio": {"data": MP3, "format": "mp3"}});
    assert_eq!(scan(&user(&both)).inline_bytes, 24);
}

/// Every row is checked on its own and all the failing ones are named, so
/// one bad row never hides the next.
#[test]
fn unreadable_audio_is_passthrough_only_and_never_empty_audio() {
    let mut wrong = Vec::new();
    for (part, file_id) in unreadable() {
        let body = user(&part);
        let got = scan(&body);
        let mut check = |ok: bool, what: &str| {
            if !ok {
                wrong.push(format!("{what}: {part}"));
            }
        };
        check(got.opaque && got.passthrough_only(), "not opaque");
        check(
            got.file_ids.contains(FileProvider::Openai) == file_id,
            if file_id { "not pinned" } else { "pinned" },
        );
        let url = part["audio_url"].as_str().unwrap_or_default();
        check(
            parsed(&body) == MediaSource::Url { url: url.into() },
            "read as audio",
        );
    }
    assert!(
        wrong.is_empty(),
        "{} wrong:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
    // A remote URL holds no inline bytes; raw PCM does.
    let remote = scan(&user(&audio_url("https://x.test/a.wav")));
    assert_eq!(remote.inline_bytes, 0);
    for url in ["HTTPS://x.test/a.wav", " Http://x.test/a.wav "] {
        assert_eq!(scan(&user(&audio_url(url))).inline_bytes, 0, "{url:?}");
    }
    let pcm = scan(&user(&audio_url(&format!("data:audio/pcm;base64,{WAV}"))));
    assert_eq!(pcm.inline_bytes, 12);
}

/// The size count is shared by every media part: a chat image's URL is
/// measured in any case and past whitespace too.
#[test]
fn an_images_inline_bytes_count_whatever_the_scheme_case() {
    for (url, want) in [
        ("data:image/png,AAAAAAAA", 8),
        ("DATA:image/png,AAAAAAAA", 8),
        (" data:image/png,AAAAAAAA", 8),
        ("Data:image/png;BASE64,AAAAAAAA", 6),
        ("https://x.test/a.png", 0),
        ("HTTPS://x.test/a.png", 0),
        (" http://x.test/a.png", 0),
    ] {
        let body = json!({"model": MODEL, "messages": [{"role": "user", "content": [
            {"type": "image_url", "image_url": {"url": url}}]}]});
        let got = scan_media(C, &body);
        assert_eq!(got.inline_bytes, want, "{url:?}");
        assert_eq!(got.kinds.names(), vec!["image"], "{url:?}");
        assert!(!got.passthrough_only(), "{url:?}");
    }
}

/// A usable `audio_url` is what an upstream reads, so an id beside it pins
/// nothing, as for an `input_image`.
#[test]
fn a_file_id_beside_a_usable_audio_url_is_not_pinned() {
    let mut part = audio_url(&wav_url());
    part["file_id"] = json!("file-1");
    let got = scan(&user(&part));
    assert!(got.file_ids.is_empty() && !got.opaque);
}

#[test]
fn audio_in_a_tool_output_is_counted_pinned_and_passthrough_only() {
    for body in tool_outputs(&audio_url(&wav_url())) {
        let got = scan(&body);
        assert_eq!(got.nested.names(), vec!["audio"], "{body}");
        assert!(got.passthrough_only() && !got.opaque, "{body}");
        assert_eq!(got.inline_bytes, 12, "{body}");
        assert!(got.file_ids.is_empty(), "{body}");
    }
    for body in tool_outputs(&json!({"type": "input_audio", "file_id": "file-1"})) {
        let got = scan(&body);
        assert!(got.passthrough_only(), "{body}");
        assert!(got.file_ids.contains(FileProvider::Openai), "{body}");
    }
}

/// What the chat wire's `audio_url` would mean is unknown: chat reads its
/// own `input_audio: {data, format}` only.
#[test]
fn guard_chat_audio_is_unchanged() {
    let body =
        |part: Value| json!({"model": MODEL, "messages": [{"role": "user", "content": [part]}]});
    assert!(scan_media(C, &body(audio_url(&wav_url()))).opaque);
    let part = json!({"type": "input_audio", "input_audio": {"data": WAV, "format": "wav"}});
    let sent = body(part.clone());
    assert!(!scan_media(C, &sent).passthrough_only());
    let req = parse_request(C, &sent).unwrap();
    let built = build_request(C, &req, "up").unwrap();
    assert_eq!(built["messages"][0]["content"][0], part);
}

#[test]
fn the_writer_sends_audio_as_an_audio_url() {
    let chat = |format: &str, data: &str| {
        let body = json!({"model": MODEL, "messages": [{"role": "user", "content": [
            {"type": "input_audio", "input_audio": {"data": data, "format": format}}]}]});
        build_request(R, &parse_request(C, &body).unwrap(), "up")
    };
    for (format, data, want) in [
        ("wav", WAV, wav_url()),
        ("mp3", MP3, format!("data:audio/mpeg;base64,{MP3}")),
    ] {
        let built = chat(format, data).unwrap();
        let part = built["input"][0]["content"][0].clone();
        assert_eq!(part, audio_url(&want));
        // What it writes, it reads.
        assert!(!scan(&user(&part)).passthrough_only());
        let media_type = if format == "wav" {
            "audio/wav"
        } else {
            "audio/mpeg"
        };
        assert_eq!(parsed(&user(&part)), inline(media_type, data));
    }
    for format in ["flac", "ogg", "pcm16"] {
        assert_eq!(
            chat(format, WAV),
            Err(BuildError::MediaUnmapped {
                kind: MediaKind::Audio
            }),
            "{format}"
        );
    }
}

#[test]
fn an_audio_url_translates_to_chat_and_gemini() {
    let req = parse_request(R, &user(&audio_url(&wav_url()))).unwrap();
    assert_eq!(
        build_request(C, &req, "up").unwrap()["messages"][0]["content"][0],
        json!({"type": "input_audio", "input_audio": {"data": WAV, "format": "wav"}})
    );
    assert_eq!(
        build_request(G, &req, "up").unwrap()["contents"][0]["parts"][0],
        json!({"inlineData": {"mimeType": "audio/wav", "data": WAV}})
    );
}

// ---------------------------------------------------------------- engine

fn codex_sse() -> &'static str {
    "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"r\",\"status\":\"in_progress\",\"output\":[]}}\n\n\
event: response.output_item.added\ndata: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"message\",\"id\":\"m1\",\"role\":\"assistant\",\"content\":[]}}\n\n\
event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"item_id\":\"m1\",\"delta\":\"codex\"}\n\n\
event: response.output_item.done\ndata: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"message\",\"id\":\"m1\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"codex\"}]}}\n\n\
event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"r\",\"status\":\"completed\",\"output\":[],\"usage\":{\"input_tokens\":3,\"output_tokens\":1,\"total_tokens\":4}}}\n\n"
}

/// A mock upstream answering any POST with `reply`.
async fn mock(reply: fn() -> axum::response::Response) -> (String, Recorder) {
    let rec = Recorder::default();
    let app = Router::new().fallback(post({
        let rec = rec.clone();
        move |h: HeaderMap, b: Bytes| {
            let rec = rec.clone();
            async move {
                rec.record(&h, &b);
                reply()
            }
        }
    }));
    (spawn(app).await, rec)
}

/// A route of one signed-in Codex HTTP OAuth account, audio verified.
async fn codex(server: &str) -> (Harness, Recorder) {
    let (base, rec) = mock(|| sse(codex_sse())).await;
    let h = Harness::new(&format!(
        r#"
{server}
[pollers]
openai_base_url = "{base}"

[subscriptions.codex.input_modalities]
"{MODEL}" = ["text", "image", "audio"]

[[accounts]]
id = "cx"
provider = "codex"
http_oauth_enabled = true

[[models]]
model = "{MODEL}"
[[models.tiers]]
target = {{ kind = "subscription_pool", provider = "codex" }}
"#
    ));
    h.db.upsert_account("cx", SubscriptionProvider::Codex, "", "active")
        .unwrap();
    let cred = OAuthCredential {
        access_token: "at-audio-test-0001".into(),
        account_ref: Some("org-1".into()),
        ..Default::default()
    };
    h.db.set_account_credential(&h.vault, "cx", &cred.to_secret(), None)
        .unwrap();
    (h, rec)
}

/// A route of one API provider of `dialect`, audio verified.
async fn api(dialect: &str, file_ids: bool) -> (Harness, Recorder) {
    let (base, rec) = if dialect == "openai_chat" {
        mock(|| {
            json_resp(
                200,
                json!({"id": "c1", "object": "chat.completion", "model": MODEL,
                    "choices": [{"index": 0, "finish_reason": "stop",
                        "message": {"role": "assistant", "content": "ok"}}],
                    "usage": {"prompt_tokens": 3, "completion_tokens": 2}}),
            )
        })
        .await
    } else {
        mock(|| {
            json_resp(
                200,
                json!({"id": "r1", "object": "response", "status": "completed",
                    "output": [{"type": "message", "role": "assistant",
                        "content": [{"type": "output_text", "text": "ok"}]}],
                    "usage": {"input_tokens": 3, "output_tokens": 2}}),
            )
        })
        .await
    };
    let h = Harness::new(&format!(
        r#"
[[api_providers]]
id = "p"
dialect = "{dialect}"
base_url = "{base}"
file_ids = {file_ids}

[[models]]
model = "{MODEL}"
input_modalities = ["text", "image", "audio"]
[[models.tiers]]
target = {{ kind = "api_provider_pool", providers = ["p"] }}
"#
    ));
    (h, rec)
}

fn assert_refused(st: StatusCode, b: &Bytes, status: StatusCode, code: &str) {
    let body: Value = serde_json::from_slice(b).unwrap_or(Value::Null);
    assert_eq!(st, status, "{body}");
    assert_eq!(body["error"]["code"], code, "{body}");
}

#[tokio::test]
async fn chat_audio_reaches_codex_as_an_audio_url() {
    let (h, rec) = codex("").await;
    for (format, data, want) in [
        ("wav", WAV, wav_url()),
        ("mp3", MP3, format!("data:audio/mpeg;base64,{MP3}")),
    ] {
        let sent = json!({"model": MODEL, "messages": [{"role": "user", "content": [
            {"type": "input_audio", "input_audio": {"data": data, "format": format}},
            {"type": "text", "text": "transcribe"}]}]});
        let (st, _, b) = h.post("/v1/chat/completions", sent).await;
        assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
        let content = rec.last_body()["input"][0]["content"].clone();
        assert_eq!(content[0], audio_url(&want), "{content}");
        assert_eq!(content[1]["text"], "transcribe");
    }
    assert_eq!(rec.count(), 2);
}

/// Codex's own parts, and a Responses client's older or unreadable ones,
/// reach Codex as sent, in a message and in both tool outputs.
#[tokio::test]
async fn a_responses_clients_audio_passes_through_to_codex_unchanged() {
    let (h, rec) = codex("").await;
    let parts = [
        audio_url(&wav_url()),
        audio_url("https://x.test/a.wav"),
        json!({"type": "input_audio", "audio_url": format!("data:audio/pcm;base64,{WAV}"),
            "format": {"type": "audio/pcm", "sample_rate": 16000}}),
        json!({"type": "input_audio", "input_audio": {"data": WAV, "format": "wav"}}),
    ];
    let mut calls = 0;
    for part in &parts {
        for sent in std::iter::once(user(part)).chain(tool_outputs(part)) {
            let (st, _, b) = h.post("/v1/responses", sent.clone()).await;
            assert_eq!(
                st,
                StatusCode::OK,
                "{sent}: {}",
                String::from_utf8_lossy(&b)
            );
            assert_eq!(rec.last_body()["input"], sent["input"]);
            calls += 1;
        }
    }
    assert_eq!(rec.count(), calls);
}

#[tokio::test]
async fn an_audio_url_reaches_a_chat_provider_and_an_unreadable_one_is_a_400() {
    let (h, rec) = api("openai_chat", true).await;
    let (st, _, b) = h.post("/v1/responses", user(&audio_url(&wav_url()))).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!(
        rec.last_body()["messages"][0]["content"][0],
        json!({"type": "input_audio", "input_audio": {"data": WAV, "format": "wav"}})
    );
    let mut refused: Vec<Value> = unreadable().iter().map(|(p, _)| user(p)).collect();
    refused.extend(tool_outputs(&audio_url(&wav_url())));
    for sent in refused {
        let (st, _, b) = h.post("/v1/responses", sent).await;
        assert_refused(
            st,
            &b,
            StatusCode::BAD_REQUEST,
            "unsupported_input_modality",
        );
    }
    assert_eq!(rec.count(), 1, "never sent empty or dropped");
}

#[tokio::test]
async fn an_audio_file_id_reaches_an_opted_in_responses_provider_only() {
    let part = json!({"type": "input_audio", "file_id": "file-1"});
    let bodies: Vec<Value> = std::iter::once(user(&part))
        .chain(tool_outputs(&part))
        .collect();
    let (cx, cx_rec) = codex("").await;
    let (plain, plain_rec) = api("openai_responses", false).await;
    let (pinned, pinned_rec) = api("openai_responses", true).await;
    for sent in &bodies {
        for h in [&cx, &plain] {
            let (st, _, b) = h.post("/v1/responses", sent.clone()).await;
            assert_refused(
                st,
                &b,
                StatusCode::BAD_REQUEST,
                "unsupported_input_modality",
            );
        }
        let (st, _, b) = pinned.post("/v1/responses", sent.clone()).await;
        assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
        assert_eq!(pinned_rec.last_body()["input"], sent["input"]);
    }
    assert_eq!((cx_rec.count(), plain_rec.count()), (0, 0));
    assert_eq!(pinned_rec.count(), bodies.len());
}

/// `audio_url` bytes count toward the inline cap (3/4 of the 2 MiB body
/// limit). A data URL without base64 counts its payload as is: 1.75 MiB of
/// inline media in a body under the limit.
#[tokio::test]
async fn audio_url_bytes_over_the_inline_cap_are_a_413() {
    let (h, rec) = codex("[server]\nmax_body_bytes = 2097152\n").await;
    for scheme in ["data:", "DATA:", " data:"] {
        let part = audio_url(&format!("{scheme}audio/wav,{}", "A".repeat(1_835_008)));
        for sent in std::iter::once(user(&part)).chain(tool_outputs(&part)) {
            let (st, _, b) = h.post("/v1/responses", sent).await;
            assert_refused(st, &b, StatusCode::PAYLOAD_TOO_LARGE, "input_too_large");
        }
    }
    assert_eq!(rec.count(), 0);
}

/// A blank `file_id` names no file: the readable audio beside it is served
/// by a provider that did not opt in to file ids.
#[tokio::test]
async fn a_blank_file_id_beside_readable_audio_is_served() {
    let (h, rec) = api("openai_chat", false).await;
    for id in ["", "  "] {
        let audio = json!({"data": WAV, "format": "wav"});
        let part = json!({"type": "input_audio", "input_audio": audio, "file_id": id});
        let (st, _, b) = h.post("/v1/responses", user(&part)).await;
        assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
        assert_eq!(
            rec.last_body()["messages"][0]["content"][0],
            json!({"type": "input_audio", "input_audio": audio})
        );
    }
    assert_eq!(rec.count(), 2);
}
