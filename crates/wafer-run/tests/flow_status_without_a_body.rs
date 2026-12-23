//! A status that allows no body (204, 205 or 304) says of the response that
//! set it that there is none. In a flow it stays, like any status, until a
//! later step sets its own. Unlike the others, it also goes when a later step
//! has a body: that body is sent, with its own step's status or 200.
//!
//! The tests read a flow's answer as a transport does
//! (`http_codec::open_response`).

use std::sync::Arc;

use futures::StreamExt;
use serde_json::{json, Value};
use wafer_block::http_codec::{collect_http_response, open_response, OpenedResponse};
use wafer_block_security_headers::SecurityHeadersBlock;
use wafer_flow::WaferFlow;
use wafer_run::*;

/// Answers what its input asks for.
struct Answer;

#[derive(Default, serde::Deserialize)]
#[serde(default)]
struct Asked {
    /// The status, when the answer names one.
    status: Option<u16>,
    /// The body of a collected answer.
    body: String,
    /// Answer an event stream of these chunks instead.
    chunks: Option<Vec<String>>,
}

fn entry(key: &str, value: &str) -> MetaEntry {
    MetaEntry {
        key: key.to_string(),
        value: value.to_string(),
    }
}

#[async_trait::async_trait]
impl Block for Answer {
    fn info(&self) -> BlockInfo {
        BlockInfo::new("test/answer", "0.0.1", "http-handler@v1", "answer fixture")
            .instance_mode(InstanceMode::Singleton)
    }

    async fn handle(&self, _ctx: &dyn Context, _msg: Message, input: InputStream) -> OutputStream {
        let input = input.collect_to_bytes().await.expect("the step's input");
        let asked: Asked = serde_json::from_slice(&input).expect("what to answer");
        let mut meta = Vec::new();
        if let Some(status) = asked.status {
            meta.push(entry("resp.status", &status.to_string()));
        }
        let Some(chunks) = asked.chunks else {
            return OutputStream::respond_with_meta(asked.body.into_bytes(), meta);
        };
        meta.push(entry("resp.content_type", "text/event-stream"));
        OutputStream::from_producer(move |sink, _cancel| async move {
            for entry in meta {
                let _ = sink.send_meta(entry).await;
            }
            for chunk in chunks {
                let _ = sink.send_chunk(chunk.into_bytes()).await;
            }
            let _ = sink.complete(Vec::new()).await;
        })
    }
}

/// A step that answers what `asked` ([`Asked`]) asks for.
fn answers(id: &str, asked: &Value) -> Value {
    json!({ "id": id, "block": "test/answer", "input": asked })
}

/// What a client gets.
#[derive(Debug, PartialEq)]
struct Sent {
    streamed: bool,
    status: u16,
    content_type: Option<String>,
    body: String,
}

/// A collected response, under the codec's default content type.
fn collected(status: u16, body: &str) -> Sent {
    Sent {
        streamed: false,
        status,
        content_type: Some("application/json".to_string()),
        body: body.to_string(),
    }
}

/// An event stream.
fn streamed(status: u16, body: &str) -> Sent {
    Sent {
        streamed: true,
        status,
        content_type: Some("text/event-stream".to_string()),
        body: body.to_string(),
    }
}

/// A response that has no body, and so no `Content-Type` either.
fn without_a_body(status: u16) -> Sent {
    Sent {
        streamed: false,
        status,
        content_type: None,
        body: String::new(),
    }
}

/// Run a flow of `steps` and send what it answers.
async fn sent(steps: Value) -> Sent {
    let mut w = Wafer::builder()
        .disable_inventory()
        .disable_lockfile()
        .build()
        .expect("empty wafer build is infallible");
    w.register_block(
        "wafer-run/security-headers",
        Arc::new(SecurityHeadersBlock::new()),
    )
    .expect("register security-headers");
    w.register_block("test/answer", Arc::new(Answer))
        .expect("register fixture");
    let flow: WaferFlow = serde_json::from_value(json!({
        "id": "site",
        "name": "site",
        "version": "0.0.1",
        "steps": steps,
    }))
    .expect("valid flow JSON");
    w.add_flow(flow).expect("add flow");
    let wafer = w.start().await.expect("start runtime");

    let out = wafer
        .run("site", Message::new("http.request"), InputStream::empty())
        .await;
    let (streamed, status, headers, body) = match open_response(out).await {
        OpenedResponse::Streamed(response) => {
            let chunks: Vec<Vec<u8>> = response
                .body
                .map(|chunk| chunk.expect("a whole body"))
                .collect()
                .await;
            (true, response.status, response.headers, chunks.concat())
        }
        OpenedResponse::Buffered(out) => {
            let parts = collect_http_response(out).await;
            (false, parts.status, parts.headers, parts.body)
        }
    };
    Sent {
        streamed,
        status,
        content_type: headers
            .into_iter()
            .find(|(name, _)| name == "Content-Type")
            .map(|(_, value)| value),
        body: String::from_utf8(body).expect("a UTF-8 body"),
    }
}

const WITHOUT_A_BODY: [u16; 3] = [204, 205, 304];

#[tokio::test]
async fn a_collected_body_after_a_status_without_one_is_sent_with_200() {
    for status in WITHOUT_A_BODY {
        let first = answers("first", &json!({ "status": status }));
        let page = answers("page", &json!({ "body": "page" }));
        assert_eq!(
            sent(json!([first, page])).await,
            collected(200, "page"),
            "after a {status}"
        );
    }
}

/// A stream that has begun is a body, also when its first chunk is empty.
#[tokio::test]
async fn a_streamed_body_after_a_status_without_one_is_sent_with_200() {
    for status in WITHOUT_A_BODY {
        let first = answers("first", &json!({ "status": status }));
        for chunks in [json!(["one, ", "two"]), json!(["", "one, ", "two"])] {
            let events = answers("events", &json!({ "chunks": chunks }));
            assert_eq!(
                sent(json!([first, events])).await,
                streamed(200, "one, two"),
                "{chunks} after a {status}"
            );
        }
    }
}

/// A step that answers without a body and without a status, collected or as a
/// stream that ends before its first chunk, leaves nothing to send: the
/// earlier status stays.
#[tokio::test]
async fn an_empty_answer_leaves_a_status_without_a_body_in_place() {
    for status in WITHOUT_A_BODY {
        let first = answers("first", &json!({ "status": status }));
        for nothing in [json!({}), json!({ "chunks": [] })] {
            let last = answers("last", &nothing);
            assert_eq!(
                sent(json!([first, last])).await,
                without_a_body(status),
                "{nothing} after a {status}"
            );
        }
    }
}

#[tokio::test]
async fn a_later_status_wins() {
    for (first, last, expected) in [
        (204, 201, collected(201, "page")),
        (204, 404, collected(404, "page")),
        // The page belongs to a 304, which allows no body.
        (204, 304, without_a_body(304)),
        (404, 204, without_a_body(204)),
    ] {
        assert_eq!(
            sent(json!([
                answers("first", &json!({ "status": first })),
                answers("last", &json!({ "status": last, "body": "page" })),
            ]))
            .await,
            expected,
            "{first}, then {last}"
        );
    }
}

/// A step that answers 404 and one that only renders the page make a 404.
#[tokio::test]
async fn any_other_status_carries_over() {
    for status in [201, 404] {
        let first = answers("first", &json!({ "status": status }));
        for (last, expected) in [
            (json!({ "body": "page" }), collected(status, "page")),
            (json!({ "chunks": ["events"] }), streamed(status, "events")),
            (json!({}), collected(status, "")),
        ] {
            assert_eq!(
                sent(json!([first, answers("last", &last)])).await,
                expected,
                "{last} after a {status}"
            );
        }
    }
}

/// The flow answers the 204 when no later step responds, also with a
/// middleware after it, and also when an earlier step had a body.
#[tokio::test]
async fn a_flow_whose_last_response_is_a_204_answers_it() {
    let page = answers("page", &json!({ "body": "page" }));
    let saved = answers("saved", &json!({ "status": 204 }));
    let middleware = json!({ "id": "headers", "block": "wafer-run/security-headers" });
    for steps in [
        json!([saved]),
        json!([saved, middleware]),
        json!([page, saved]),
    ] {
        assert_eq!(sent(steps.clone()).await, without_a_body(204), "{steps}");
    }
}

/// A fan-out's body is the array of its items' results. Neither an item's
/// status nor that of a step before it keeps the array from being sent.
#[tokio::test]
async fn a_fan_out_is_sent_after_a_status_without_a_body() {
    let fan_out = json!({ "id": "each-item", "block": "test/answer", "each": "$.list.items" });
    let list = |items: Value| {
        let body = json!({ "items": items }).to_string();
        answers("list", &json!({ "body": body }))
    };
    let saved = answers("saved", &json!({ "status": 204 }));
    assert_eq!(
        sent(json!([
            list(json!([{ "body": "1" }, { "status": 204 }])),
            fan_out
        ]))
        .await,
        collected(200, "[1,null]"),
        "the last item answers 204"
    );
    assert_eq!(
        sent(json!([list(json!([])), saved, fan_out])).await,
        collected(200, "[]"),
        "no item, after a step that answers 204"
    );
}
