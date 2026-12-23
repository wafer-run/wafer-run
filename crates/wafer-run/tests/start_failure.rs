//! A block that cannot do its job says so in `Start`: `Wafer::start()` then
//! stops every block again and returns `RuntimeError::BlockStart`.
//! `wafer-run/http-listener` opens its port in `Start`, so a runtime that
//! started can be reached.

use std::{
    net::{TcpListener, TcpStream},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

use async_trait::async_trait;
use serde_json::json;
use wafer_block::{
    streams::{input::InputStream, output::OutputStream},
    Block, BlockInfo, Context, ErrorCode, LifecycleEvent, LifecycleType, Message, WaferError,
};
use wafer_run::{RuntimeError, Wafer};

// Registers `wafer-run/http-listener` in every runtime built here.
wafer_block::use_static_blocks!(wafer_block_http_listener);

const LISTENER: &str = "wafer-run/http-listener";

/// Records that it was stopped.
struct Recorder {
    stopped: Arc<AtomicBool>,
}

#[async_trait]
impl Block for Recorder {
    fn info(&self) -> BlockInfo {
        BlockInfo::new("test/recorder", "0.1.0", "test/iface@v1", "test")
    }

    async fn handle(&self, _ctx: &dyn Context, _msg: Message, _input: InputStream) -> OutputStream {
        OutputStream::respond(Vec::new())
    }

    async fn lifecycle(&self, _ctx: &dyn Context, event: LifecycleEvent) -> Result<(), WaferError> {
        if event.event_type == LifecycleType::Stop {
            self.stopped.store(true, Ordering::SeqCst);
        }
        Ok(())
    }
}

/// Fails its `Start`.
struct Unstartable(&'static str);

#[async_trait]
impl Block for Unstartable {
    fn info(&self) -> BlockInfo {
        BlockInfo::new(self.0, "0.1.0", "test/iface@v1", "test")
    }

    async fn handle(&self, _ctx: &dyn Context, _msg: Message, _input: InputStream) -> OutputStream {
        OutputStream::respond(Vec::new())
    }

    async fn lifecycle(&self, _ctx: &dyn Context, event: LifecycleEvent) -> Result<(), WaferError> {
        if event.event_type == LifecycleType::Start {
            return Err(WaferError::new(
                ErrorCode::Unavailable,
                format!("{} has no upstream", self.0),
            ));
        }
        Ok(())
    }
}

/// A runtime whose listener has the config `listener`, and the flag that
/// says its blocks were stopped.
fn runtime(listener: serde_json::Value) -> (Wafer, Arc<AtomicBool>) {
    let mut wafer = Wafer::builder()
        .disable_lockfile()
        .build()
        .expect("build the runtime");
    wafer.add_block_config(LISTENER, listener);
    let stopped = Arc::new(AtomicBool::new(false));
    let recorder = Recorder {
        stopped: stopped.clone(),
    };
    wafer
        .register_block("test/recorder", Arc::new(recorder))
        .expect("register the recorder");
    (wafer, stopped)
}

/// A loopback address nothing listens on.
fn free_address() -> String {
    TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .expect("find a free port")
        .to_string()
}

#[tokio::test]
async fn a_port_that_is_taken_fails_the_start() {
    let held = TcpListener::bind("127.0.0.1:0").expect("hold a port");
    let addr = held.local_addr().expect("the held address").to_string();
    let (wafer, stopped) = runtime(json!({ "listen": addr, "flow": "echo" }));

    let Err(err) = wafer.start().await else {
        panic!("the runtime started");
    };

    assert!(
        matches!(&err, RuntimeError::BlockStart(failed) if failed.len() == 1 && failed[0].block == LISTENER),
        "{err}"
    );
    assert!(err.to_string().contains(&addr), "{err}");
    assert!(
        stopped.load(Ordering::SeqCst),
        "a failed start stops the blocks again"
    );
}

#[tokio::test]
async fn a_listener_whose_settings_are_refused_fails_the_start() {
    let (wafer, stopped) = runtime(json!({
        "listen": free_address(),
        "flow": "echo",
        "max_body_bytes": "abc",
    }));

    let Err(err) = wafer.start().await else {
        panic!("the runtime started");
    };

    assert!(
        matches!(&err, RuntimeError::BlockStart(failed) if failed.len() == 1 && failed[0].block == LISTENER),
        "{err}"
    );
    assert!(
        stopped.load(Ordering::SeqCst),
        "a failed start stops the blocks again"
    );
}

/// A listener that is linked in but given nothing to serve is not a failure.
#[tokio::test]
async fn a_listener_without_a_flow_opens_nothing() {
    let addr = free_address();
    let (wafer, _) = runtime(json!({ "listen": addr }));

    let wafer = wafer.start().await.expect("start the runtime");

    TcpListener::bind(&addr).expect("the port stays free");
    wafer.shutdown().await;
}

#[tokio::test]
async fn the_port_is_open_when_start_returns() {
    let addr = free_address();
    let (wafer, _) = runtime(json!({ "listen": addr, "flow": "echo" }));

    let wafer = wafer.start().await.expect("start the runtime");

    // Blocking, on a single-threaded runtime: no task runs between `start`
    // and this call, so nothing can open the port late.
    TcpStream::connect(&addr).expect("the port is open");
    wafer.shutdown().await;
}

/// One error names every block that failed, sorted by name, and the port of
/// the listener that did start is closed again.
#[tokio::test]
async fn every_block_that_fails_to_start_is_reported() {
    let addr = free_address();
    let (mut wafer, stopped) = runtime(json!({ "listen": addr, "flow": "echo" }));
    for name in ["test/d", "test/b", "test/a", "test/c"] {
        wafer
            .register_block(name, Arc::new(Unstartable(name)))
            .expect("register a block");
    }

    let Err(err) = wafer.start().await else {
        panic!("the runtime started");
    };

    let RuntimeError::BlockStart(failed) = &err else {
        panic!("{err}");
    };
    let blocks: Vec<&str> = failed.iter().map(|f| f.block.as_str()).collect();
    assert_eq!(blocks, ["test/a", "test/b", "test/c", "test/d"]);
    for name in blocks {
        assert!(
            err.to_string().contains(&format!("{name} has no upstream")),
            "{err}"
        );
    }
    assert!(
        stopped.load(Ordering::SeqCst),
        "a failed start stops the blocks again"
    );
    TcpListener::bind(&addr).expect("the listener's port is closed again");
}
