//! A process that serves a SQLite database and stops leaves the whole
//! database in its file: `shutdown`, drop the runtime, end. Whoever copies
//! the file of a stopped server then has everything.
//!
//! Each case runs in a process of its own, this test program started again
//! for the one ignored test below, because the end of the process is part of
//! what is tested.
#![cfg(not(target_arch = "wasm32"))]

use std::{path::Path, process::Command, sync::Arc, time::Duration};

use wafer_block_sqlite::service::SQLiteDatabaseService;
use wafer_core::interfaces::database::service::DatabaseService;
use wafer_run::*;

wafer_block::use_static_blocks!(wafer_block_http_listener);

const DATABASE: &str = "CLEAN_STOP_TEST_DATABASE";
const STOP: &str = "CLEAN_STOP_TEST_STOP";
const ROWS: i64 = 50;

/// Never ends by itself.
const ENDLESS: &str =
    "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n) SELECT max(i) FROM n";

async fn count(database: &SQLiteDatabaseService) -> i64 {
    let rows = database
        .query_raw("SELECT count(*) AS n FROM notes", &[])
        .await
        .expect("count");
    rows[0].data["n"].as_i64().expect("a number")
}

/// The server: a runtime with the database block and an open HTTP port, some
/// rows written and read, then the stop that `STOP` names.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "the server process of the other tests"]
async fn server() {
    let path = std::env::var(DATABASE).expect("the database to serve");
    let database = Arc::new(SQLiteDatabaseService::open(&path).expect("open the database"));
    let mut wafer = Wafer::builder()
        .disable_lockfile()
        .build()
        .expect("build the runtime");
    wafer_core::service_blocks::database::register_with(&mut wafer, database.clone())
        .expect("register the database");
    wafer.add_block_config(
        "wafer-run/http-listener",
        serde_json::json!({ "listen": "127.0.0.1:0", "dispatch_target": "wafer-run/database" }),
    );
    let wafer = wafer.start().await.expect("start the runtime");

    database
        .exec_raw(
            "CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT)",
            &[],
        )
        .await
        .expect("create the table");
    for i in 0..ROWS {
        database
            .exec_raw(
                "INSERT INTO notes (id, body) VALUES (?1, ?2)",
                &[i.into(), "a note ".repeat(40).into()],
            )
            .await
            .expect("insert a row");
    }
    // Reads run on the read-only connections, which are then in use too.
    for _ in 0..4 {
        assert_eq!(count(&database).await, ROWS);
    }

    match std::env::var(STOP).expect("how to stop").as_str() {
        "hard" => std::process::abort(),
        "busy" => {
            // Queries that do not end, whose callers have given up: on both
            // read-only connections and on the one that writes.
            let limit = Duration::from_millis(200);
            for _ in 0..2 {
                let read = database.query_raw(ENDLESS, &[]);
                assert!(tokio::time::timeout(limit, read).await.is_err());
            }
            let sql = format!("INSERT INTO notes (id) {ENDLESS}");
            let write = database.exec_raw(&sql, &[]);
            assert!(tokio::time::timeout(limit, write).await.is_err());
        }
        _ => {}
    }
    drop(database);
    wafer.shutdown().await;
    drop(wafer);
    std::process::exit(0);
}

/// Run the server on `database` until it has stopped. One that does not stop
/// within a minute is killed and fails the test.
fn serve_and_stop(database: &Path, stop: &str) -> std::process::ExitStatus {
    let mut server = Command::new(std::env::current_exe().expect("this test program"))
        .args(["--exact", "server", "--ignored", "--nocapture"])
        .env(DATABASE, database)
        .env(STOP, stop)
        .spawn()
        .expect("run the server");
    for _ in 0..600 {
        if let Some(status) = server.try_wait().expect("ask for the server") {
            return status;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    server.kill().expect("kill the server");
    server.wait().expect("wait for the server");
    panic!("the server does not stop");
}

#[tokio::test]
async fn after_a_clean_stop_the_database_file_holds_everything() {
    the_file_holds_everything_after("clean").await;
}

#[tokio::test]
async fn queries_that_do_not_end_do_not_hold_up_a_clean_stop() {
    the_file_holds_everything_after("busy").await;
}

async fn the_file_holds_everything_after(stop: &str) {
    let dir = tempfile::tempdir().expect("a folder");
    let path = dir.path().join("app.db");
    assert!(serve_and_stop(&path, stop).success());

    let left: Vec<_> = std::fs::read_dir(dir.path())
        .expect("list the folder")
        .map(|entry| entry.expect("an entry").file_name())
        .collect();
    assert_eq!(left, ["app.db"], "the log is written back and removed");

    // What a person has who copies the one file.
    let copy = dir.path().join("copy.db");
    std::fs::copy(&path, &copy).expect("copy the file");
    let database = SQLiteDatabaseService::open(copy.to_str().unwrap()).expect("open the copy");
    assert_eq!(count(&database).await, ROWS);
}

#[tokio::test]
async fn after_a_hard_stop_the_next_start_has_everything() {
    let dir = tempfile::tempdir().expect("a folder");
    let path = dir.path().join("app.db");
    assert!(!serve_and_stop(&path, "hard").success());

    let database = SQLiteDatabaseService::open(path.to_str().unwrap()).expect("open again");
    assert_eq!(count(&database).await, ROWS);
}
