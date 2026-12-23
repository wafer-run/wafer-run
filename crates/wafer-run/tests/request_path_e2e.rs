//! A request's path has one spelling, end to end: raw HTTP/1.1 bytes sent to
//! the real listener pass the real router to a handler block, or to the real
//! web block over in-memory storage.
//!
//! The client writes the request line byte for byte. An HTTP client library
//! would resolve and re-encode the path before sending it.
//!
//! One test runs the flow with messages of its own instead, as an embedding
//! host does.

use std::{
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};

use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};
use wafer_block::{
    response::ok_json,
    streams::{input::InputStream, output::OutputStream},
    Block, BlockInfo, Context, ErrorCode, Message, WaferError,
};
// Linked for their `register_static_block!` entries: the runtime registers
// the listener, the router and the web block from them.
use wafer_block_http_listener as _;
use wafer_block_router as _;
use wafer_block_web as _;
use wafer_core::interfaces::storage::service::{
    FolderInfo, ListOptions, ObjectInfo, ObjectList, StorageError, StorageService,
};
use wafer_run::Wafer;

const FLOW: &str = r#"{
    "id": "test/site",
    "name": "Site",
    "version": "0.0.1",
    "steps": [{ "id": "router", "block": "wafer-run/router" }],
    "config": { "on_error": "stop" }
}"#;

/// The block every route but the last one goes to.
const HANDLER: &str = "test/handler";

/// Answers with the path it was handed, from every key that carries it.
struct Handler;

#[async_trait]
impl Block for Handler {
    fn info(&self) -> BlockInfo {
        BlockInfo::new(HANDLER, "0.0.1", "http-handler@v1", "answers with its path")
    }

    async fn handle(&self, _ctx: &dyn Context, msg: Message, _input: InputStream) -> OutputStream {
        ok_json(&json!({
            "kind": msg.kind,
            "req.resource": msg.path(),
            "http.path": msg.get_meta("http.path"),
            "http.raw_path": msg.get_meta("http.raw_path"),
            "req.param.id": msg.get_meta("req.param.id"),
        }))
    }
}

/// What [`Handler`] answers when a request sent as `sent` has the path `path`
/// and its route bound `id`.
fn handled(sent: &str, path: &str, id: &str) -> Value {
    json!({
        "kind": format!("GET:{path}"),
        "req.resource": path,
        "http.path": path,
        "http.raw_path": sent,
        "req.param.id": id,
    })
}

/// The folder the web block serves: its default `web_root`.
const SITE_FOLDER: &str = "wafer-run/web/public";

/// The files in it. The body of each is its own key, so an answer says which
/// file it is.
const FILES: [&str; 12] = [
    "index.html",
    "private/x.txt",
    "@admin/x.txt",
    "my files/x.txt",
    "privé/x.txt",
    "x/secret.txt",
    "a b.txt",
    "café.txt",
    "photo (1).txt",
    "a+b.txt",
    "a*b.txt",
    "100%.txt",
];

/// Read-only storage holding [`FILES`].
struct Files;

#[async_trait]
impl StorageService for Files {
    async fn get(&self, folder: &str, key: &str) -> Result<(Vec<u8>, ObjectInfo), StorageError> {
        if folder != SITE_FOLDER || !FILES.contains(&key) {
            return Err(StorageError::NotFound);
        }
        let info = ObjectInfo {
            key: key.to_string(),
            size: key.len() as i64,
            content_type: "text/plain".to_string(),
            last_modified: chrono::DateTime::<chrono::Utc>::UNIX_EPOCH,
        };
        Ok((key.as_bytes().to_vec(), info))
    }
    async fn put(&self, _: &str, _: &str, _: &[u8], _: &str) -> Result<(), StorageError> {
        unreachable!("the web block only reads")
    }
    async fn delete(&self, _: &str, _: &str) -> Result<(), StorageError> {
        unreachable!("the web block only reads")
    }
    async fn list(&self, _: &str, _: &ListOptions) -> Result<ObjectList, StorageError> {
        unreachable!("the web block does not list")
    }
    async fn create_folder(&self, _: &str, _: bool) -> Result<(), StorageError> {
        unreachable!("the web block only reads")
    }
    async fn delete_folder(&self, _: &str) -> Result<(), StorageError> {
        unreachable!("the web block only reads")
    }
    async fn list_folders(&self) -> Result<Vec<FolderInfo>, StorageError> {
        unreachable!("the web block does not list")
    }
}

/// A running site: four folders, the one path `/x/%2A%2A` and
/// `/items/{id}/tags` go to [`Handler`], everything else to the web block.
struct Site {
    wafer: Arc<Wafer>,
    addr: SocketAddr,
}

impl Site {
    /// Start it with `web` as the web block's config and wait until it
    /// accepts connections.
    async fn start(web: Value) -> Self {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .expect("reserve a loopback port")
            .port();
        let addr = SocketAddr::from(([127, 0, 0, 1], port));

        let mut wafer = Wafer::builder()
            .disable_lockfile()
            .build()
            .expect("Wafer::build");
        wafer.add_flow_json(FLOW).expect("register the flow");
        wafer.add_block_config(
            "wafer-run/http-listener",
            json!({ "listen": addr.to_string(), "flow": "test/site" }),
        );
        wafer.add_block_config(
            "wafer-run/router",
            json!({ "routes": [
                { "path": "/private/**", "block": HANDLER },
                { "path": "/@admin/**", "block": HANDLER },
                { "path": "/my files/**", "block": HANDLER },
                { "path": "/privé/**", "block": HANDLER },
                { "path": "/x/%2A%2A", "block": HANDLER },
                { "path": "/items/{id}/tags", "block": HANDLER },
                { "path": "/**", "block": "wafer-run/web" },
            ]}),
        );
        wafer.add_block_config("wafer-run/web", web);
        wafer
            .register_block(HANDLER, Arc::new(Handler))
            .expect("register the handler");
        wafer_core::service_blocks::storage::register_with(&mut wafer, Arc::new(Files))
            .expect("register the storage");
        let wafer = wafer.start().await.expect("start the runtime");

        let deadline = Instant::now() + Duration::from_secs(5);
        while TcpStream::connect(addr).await.is_err() {
            assert!(
                Instant::now() < deadline,
                "the listener never came up on {addr}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Self { wafer, addr }
    }

    /// `GET path`, with `path` on the request line as it is written here:
    /// the status and the body.
    async fn get(&self, path: &str) -> (u16, String) {
        let mut stream = TcpStream::connect(self.addr)
            .await
            .expect("connect to the listener");
        let request =
            format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
        stream
            .write_all(request.as_bytes())
            .await
            .expect("send the request");
        let mut response = String::new();
        stream
            .read_to_string(&mut response)
            .await
            .expect("read the response");
        let (head, body) = response
            .split_once("\r\n\r\n")
            .unwrap_or_else(|| panic!("{path}: no response head in {response:?}"));
        let status = head
            .split(' ')
            .nth(1)
            .and_then(|status| status.parse().ok())
            .unwrap_or_else(|| panic!("{path}: no status line in {head:?}"));
        (status, body.to_string())
    }

    /// Request every row's path and compare what [`Handler`] saw. A file the
    /// web block answered with shows as its name.
    async fn assert_handled<const N: usize>(&self, rows: [(&str, Value); N]) {
        let mut wrong = Vec::new();
        for (sent, expected) in rows {
            let (_, body) = self.get(sent).await;
            let seen = serde_json::from_str(&body).unwrap_or(Value::String(body));
            if seen != expected {
                wrong.push((sent, seen));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// Run the flow with a message written here instead of by the listener,
    /// with `path` as its `req.resource`: the body, or the error's code.
    async fn run(&self, path: &str) -> Result<String, ErrorCode> {
        let mut msg = Message::new(format!("GET:{path}"));
        msg.set_meta("req.action", "retrieve");
        msg.set_meta("req.resource", path);
        let output = self
            .wafer
            .run("test/site", msg, InputStream::empty())
            .await
            .collect_buffered()
            .await;
        match output {
            Ok(response) => Ok(String::from_utf8(response.body).expect("a text body")),
            Err(terminal) => Err(WaferError::from(terminal).code),
        }
    }

    async fn stop(self) {
        self.wafer.shutdown().await;
    }
}

/// A route matches every way to write its path, however the route itself is
/// written, and the block behind it is handed one spelling of that path, with
/// the path as received beside it.
#[tokio::test]
async fn a_route_matches_every_way_to_write_its_path() {
    let site = Site::start(json!({})).await;
    site.assert_handled(
        [
            ("/private/x.txt", "/private/x.txt"),
            ("/%70rivate/x.txt", "/private/x.txt"),
            ("//private/x.txt", "/private/x.txt"),
            ("/private//x.txt", "/private/x.txt"),
            ("/./private/x.txt", "/private/x.txt"),
            ("/a/../private/x.txt", "/private/x.txt"),
            ("/a/%2e%2e/private/x.txt", "/private/x.txt"),
            ("/@admin/x.txt", "/@admin/x.txt"),
            ("/%40admin/x.txt", "/@admin/x.txt"),
            ("/my%20files/x.txt", "/my%20files/x.txt"),
            ("/priv%C3%A9/x.txt", "/priv%C3%A9/x.txt"),
            ("/priv%c3%a9/x.txt", "/priv%C3%A9/x.txt"),
            ("/privé/x.txt", "/priv%C3%A9/x.txt"),
        ]
        .map(|(sent, path)| (sent, handled(sent, path, ""))),
    )
    .await;
    site.stop().await;
}

/// A `*` in a path is text, and so is an escaped one in a route: the route
/// `/x/%2A%2A` is the one path `/x/**`, not the folder `/x`.
#[tokio::test]
async fn a_route_that_spells_a_star_is_one_path() {
    let site = Site::start(json!({})).await;
    assert_eq!(
        site.get("/x/secret.txt").await,
        (200, "x/secret.txt".to_string())
    );
    site.assert_handled(
        ["/x/**", "/x/%2A%2A", "/x/%2a%2a"].map(|sent| (sent, handled(sent, "/x/%2A%2A", ""))),
    )
    .await;
    site.stop().await;
}

/// An escaped `/` stays inside its segment, so it stays inside the parameter
/// that segment is bound to.
#[tokio::test]
async fn an_escaped_slash_stays_in_its_route_parameter() {
    let site = Site::start(json!({})).await;
    site.assert_handled(
        [
            ("/items/7/tags", "7"),
            ("/items/a%2Fb/tags", "a%2Fb"),
            ("/items/a%2fb/tags", "a%2Fb"),
            ("/items/caf%c3%a9/tags", "caf%C3%A9"),
        ]
        .map(|(sent, id)| (sent, handled(sent, &format!("/items/{id}/tags"), id))),
    )
    .await;
    assert_eq!(site.get("/items/a/b/tags").await.0, 404);
    site.stop().await;
}

/// A file is served under every spelling of its name.
#[tokio::test]
async fn a_file_is_served_under_every_spelling_of_its_name() {
    let rows = [
        ("/a%20b.txt", "a b.txt"),
        ("/caf%C3%A9.txt", "café.txt"),
        ("/caf%c3%a9.txt", "café.txt"),
        ("/café.txt", "café.txt"),
        ("/photo%20(1).txt", "photo (1).txt"),
        ("/photo%20%281%29.txt", "photo (1).txt"),
        ("/a+b.txt", "a+b.txt"),
        ("/a%2Bb.txt", "a+b.txt"),
        ("/a*b.txt", "a*b.txt"),
        ("/a%2Ab.txt", "a*b.txt"),
        ("/100%25.txt", "100%.txt"),
        ("/100%.txt", "100%.txt"),
    ];
    let site = Site::start(json!({})).await;
    let mut served = Vec::new();
    for (sent, _) in rows {
        served.push((sent, site.get(sent).await));
    }
    assert_eq!(
        served,
        rows.map(|(sent, name)| (sent, (200, name.to_string())))
    );
    site.stop().await;
}

/// A deep link that names no file gets the index of a single-page site, an
/// escaped `/` in it included. A dotfile does not, and without `web_spa`
/// nothing does.
#[tokio::test]
async fn a_deep_link_gets_the_index_of_a_single_page_site() {
    for (web, deep_link) in [
        (json!({ "web_spa": true }), Some("index.html")),
        (json!({}), None),
    ] {
        let site = Site::start(web.clone()).await;
        for (sent, page) in [
            ("/files/docs", deep_link),
            ("/files/docs%2Fa", deep_link),
            ("/.git/config", None),
            ("/%2Egit/config", None),
        ] {
            let (status, body) = site.get(sent).await;
            match page {
                Some(page) => assert_eq!((status, body.as_str()), (200, page), "{web} {sent}"),
                None => assert_eq!(status, 404, "{web} {sent}: {body}"),
            }
        }
        site.stop().await;
    }
}

/// A host that writes the message itself writes the path in its one spelling.
/// That one reaches the path's route. Another one names no file, with
/// `web_spa` or without.
#[tokio::test]
async fn a_message_written_by_hand_has_the_path_in_its_one_spelling() {
    for web in [json!({}), json!({ "web_spa": true })] {
        let site = Site::start(web.clone()).await;
        let mut served = Vec::new();
        for path in [
            "/%70rivate/x.txt",
            "/a/%2e%2e/private/x.txt",
            "/a/../private/x.txt",
            "//private/x.txt",
            "/priv%c3%a9/x.txt",
        ] {
            let answer = site.run(path).await;
            if answer != Err(ErrorCode::NotFound) {
                served.push((path, answer));
            }
        }
        assert!(served.is_empty(), "{web}: {served:#?}");

        for path in ["/private/x.txt", "/priv%C3%A9/x.txt"] {
            let body = site
                .run(path)
                .await
                .unwrap_or_else(|code| panic!("{web} {path}: {code:?}"));
            let seen: Value = serde_json::from_str(&body)
                .unwrap_or_else(|_| panic!("{web} {path} did not reach the handler: {body}"));
            assert_eq!(seen["req.resource"], path, "{web}");
        }
        site.stop().await;
    }
}
