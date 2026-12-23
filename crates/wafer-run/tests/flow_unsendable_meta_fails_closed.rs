//! A step whose response meta no transport can send fails the flow closed:
//! the executor refuses it before laying it over the flow message, so a
//! responder's malformed `Content-Security-Policy` cannot displace the
//! `wafer-run/security-headers` middleware's, and the client gets a 500 that
//! still carries the middleware's headers — never a page with no CSP.
//! Rendered by the real HTTP codec (`http_codec::collect_http_response`).

use std::sync::Arc;

use wafer_block::http_codec::{build_http_message, collect_http_response, HttpResponseParts};
use wafer_block_security_headers::SecurityHeadersBlock;
use wafer_flow::WaferFlow;
use wafer_run::*;

/// Responds with a page whose meta holds `unsendable`.
struct Page {
    unsendable: MetaEntry,
}

#[async_trait::async_trait]
impl Block for Page {
    fn info(&self) -> BlockInfo {
        BlockInfo::new(
            "test/page",
            "0.0.1",
            "http-handler@v1",
            "unsendable meta fixture",
        )
        .instance_mode(InstanceMode::Singleton)
    }

    async fn handle(&self, _ctx: &dyn Context, _msg: Message, _input: InputStream) -> OutputStream {
        OutputStream::respond_with_meta(
            b"<p>page</p>".to_vec(),
            vec![
                self.unsendable.clone(),
                MetaEntry {
                    key: "resp.content_type".into(),
                    value: "text/html".into(),
                },
            ],
        )
    }
}

fn header<'a>(parts: &'a HttpResponseParts, name: &str) -> Vec<&'a str> {
    parts
        .headers
        .iter()
        .filter(|(n, _)| n.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
        .collect()
}

/// What a client gets from the `wafer-run/security-headers` middleware
/// followed by a [`Page`] whose meta holds `key: value`.
async fn get_page(key: &str, value: &str) -> HttpResponseParts {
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
    let unsendable = MetaEntry {
        key: key.into(),
        value: value.into(),
    };
    w.register_block("test/page", Arc::new(Page { unsendable }))
        .expect("register fixture");
    let flow: WaferFlow = serde_json::from_value(serde_json::json!({
        "id": "site",
        "name": "site",
        "version": "0.0.1",
        "steps": [
            { "id": "security-headers", "block": "wafer-run/security-headers" },
            { "id": "page", "block": "test/page" },
        ],
    }))
    .expect("valid flow JSON");
    w.add_flow(flow).unwrap();
    let wafer = w.start().await.expect("start runtime");

    collect_http_response(
        wafer
            .run(
                "site",
                build_http_message("GET", "/", "", "127.0.0.1", [("Host", "a.example")]),
                InputStream::empty(),
            )
            .await,
    )
    .await
}

/// `parts` is the 500 for the page's meta, under the middleware's headers.
fn assert_500_under_the_middleware_headers(parts: &HttpResponseParts) {
    assert_eq!(parts.status, 500, "{parts:?}");
    let csp = header(parts, "Content-Security-Policy");
    assert_eq!(csp.len(), 1, "the middleware's CSP must survive: {parts:?}");
    assert!(
        csp[0].contains("frame-ancestors"),
        "the baseline CSP, not the responder's: {parts:?}"
    );
    assert!(csp[0].is_ascii(), "{parts:?}");
    assert_eq!(header(parts, "X-Content-Type-Options"), vec!["nosniff"]);
    assert_eq!(header(parts, "Content-Type"), vec!["application/json"]);
    let body: serde_json::Value = serde_json::from_slice(&parts.body).expect("a JSON error body");
    assert_eq!(body["error"], "Internal", "{body}");
}

/// The page's CSP holds a smart quote (U+2019).
#[tokio::test]
async fn a_malformed_responder_csp_is_a_500_keeping_the_middleware_csp() {
    let parts = get_page(
        "resp.header.Content-Security-Policy",
        "script-src \u{2019}self\u{2019}",
    )
    .await;
    assert_500_under_the_middleware_headers(&parts);
}

/// The page's status is an integer, but not one a response can have.
#[tokio::test]
async fn a_responder_status_outside_200_to_599_is_a_500_keeping_the_middleware_headers() {
    for status in ["150", "600"] {
        let parts = get_page("resp.status", status).await;
        assert_500_under_the_middleware_headers(&parts);
    }
}
