//! A site's pages, served by the real web block from a folder on the disk:
//! what a visitor gets for the address of a folder, and for a file that cannot
//! be read.

use std::{path::Path, sync::Arc};

use serde_json::json;
use wafer_block::{
    http_codec::{collect_http_response, HttpResponseParts},
    streams::input::InputStream,
    Message,
};
use wafer_block_local_storage::service::LocalStorageService;
// Linked for its `register_static_block!` entry.
use wafer_block_web as _;
use wafer_run::Wafer;

const FLOW: &str = r#"{
    "id": "test/site",
    "name": "Site",
    "version": "0.0.1",
    "steps": [{ "id": "web", "block": "wafer-run/web" }],
    "config": { "on_error": "stop" }
}"#;

/// A runtime that serves `files` from the storage folder `root`.
async fn site(root: &Path, files: &[(&str, &str)]) -> Arc<Wafer> {
    let pages = root.join("wafer-run/web/public");
    for (name, text) in files {
        let file = pages.join(name);
        std::fs::create_dir_all(file.parent().expect("a folder")).expect("create it");
        std::fs::write(file, text).expect("write the page");
    }
    let mut wafer = Wafer::builder()
        .disable_lockfile()
        .build()
        .expect("build the runtime");
    wafer.add_flow_json(FLOW).expect("register the flow");
    wafer.add_block_config("wafer-run/web", json!({}));
    let storage = LocalStorageService::new(root).expect("open the storage");
    wafer_core::service_blocks::storage::register_with(&mut wafer, Arc::new(storage))
        .expect("register the storage");
    wafer.start().await.expect("start the runtime")
}

/// The answer to `GET path`, as every HTTP adapter sends it.
async fn get(wafer: &Wafer, path: &str) -> HttpResponseParts {
    let mut msg = Message::new(format!("GET:{path}"));
    msg.set_meta("req.action", "retrieve");
    msg.set_meta("req.resource", path);
    collect_http_response(wafer.run("test/site", msg, InputStream::empty()).await).await
}

#[tokio::test]
async fn a_folder_answers_with_its_index_page_or_not_found() {
    let root = tempfile::tempdir().expect("a folder");
    let wafer = site(
        root.path(),
        &[
            ("index.html", "home"),
            ("docs/index.html", "the docs"),
            ("pictures/one.txt", "a picture"),
        ],
    )
    .await;

    for path in ["/docs", "/docs/"] {
        let answer = get(&wafer, path).await;
        assert_eq!(
            (answer.status, &*answer.body),
            (200, &b"the docs"[..]),
            "{path}"
        );
    }
    let long = format!("/{}", "n".repeat(300));
    for path in ["/pictures", "/index.html/x", "/gone", &long] {
        assert_eq!(get(&wafer, path).await.status, 404, "{path}");
    }
}

/// A file the disk does not give, here a link that leads to itself, is the
/// server's failure. The answer says that and nothing about the disk.
#[cfg(unix)]
#[tokio::test]
async fn a_file_that_cannot_be_read_answers_without_its_place_on_the_disk() {
    let root = tempfile::tempdir().expect("a folder");
    let wafer = site(root.path(), &[("index.html", "home")]).await;
    let file = root.path().join("wafer-run/web/public/loop.txt");
    std::os::unix::fs::symlink("loop.txt", file).expect("create the link");

    let answer = get(&wafer, "/loop.txt").await;
    assert_eq!(answer.status, 500);
    let body: serde_json::Value = serde_json::from_slice(&answer.body).expect("JSON");
    assert_eq!(
        body,
        json!({ "error": "Internal", "message": "internal storage error" })
    );
}
