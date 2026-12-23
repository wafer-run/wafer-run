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

/// Fails its `Start`, and its `Init` too when it has an `init_error`.
struct Unstartable {
    name: &'static str,
    init_error: Option<&'static str>,
}

#[async_trait]
impl Block for Unstartable {
    fn info(&self) -> BlockInfo {
        BlockInfo::new(self.name, "0.1.0", "test/iface@v1", "test")
    }

    async fn handle(&self, _ctx: &dyn Context, _msg: Message, _input: InputStream) -> OutputStream {
        OutputStream::respond(Vec::new())
    }

    async fn lifecycle(&self, _ctx: &dyn Context, event: LifecycleEvent) -> Result<(), WaferError> {
        let error = match event.event_type {
            LifecycleType::Init => self.init_error,
            LifecycleType::Start => Some("no upstream"),
            LifecycleType::Stop => None,
        };
        error.map_or(Ok(()), |message| {
            Err(WaferError::new(ErrorCode::Unavailable, message))
        })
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

/// Starts a runtime whose listener cannot start with the config `listener`.
/// The text of the error, which names no other block.
async fn listener_start_error(listener: serde_json::Value) -> String {
    let (wafer, stopped) = runtime(listener);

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
    err.to_string()
}

/// A socket that holds a loopback port, and its address.
fn held_port() -> (TcpListener, String) {
    let held = TcpListener::bind("127.0.0.1:0").expect("hold a port");
    let addr = held.local_addr().expect("the held address").to_string();
    (held, addr)
}

#[tokio::test]
async fn a_port_that_is_taken_fails_the_start() {
    let (_held, addr) = held_port();

    let err = listener_start_error(json!({ "listen": addr, "flow": "echo" })).await;

    assert!(err.contains(&addr), "{err}");
}

/// The error names the setting that `Init` refused.
#[tokio::test]
async fn a_listener_whose_settings_are_refused_fails_the_start() {
    let err = listener_start_error(json!({
        "listen": "127.0.0.1:0",
        "flow": "echo",
        "max_body_bytes": "abc",
    }))
    .await;

    assert!(err.contains("max_body_bytes"), "{err}");
}

#[tokio::test]
async fn a_flow_without_a_listen_address_fails_the_start() {
    let err = listener_start_error(json!({ "flow": "echo" })).await;

    assert!(err.contains("listen (host:port) is required"), "{err}");
}

/// A listener that is linked in but given nothing to serve is not a failure:
/// it does not touch its address, which another socket holds here.
#[tokio::test]
async fn a_listener_without_a_flow_opens_nothing() {
    let (_held, addr) = held_port();
    let (wafer, _) = runtime(json!({ "listen": addr }));

    let wafer = wafer.start().await.expect("start the runtime");

    wafer.shutdown().await;
}

/// The `listening` event names the port that is open, also when the system
/// chose it.
#[tokio::test]
#[tracing_test::traced_test]
async fn the_port_is_open_when_start_returns() {
    let (wafer, _) = runtime(json!({ "listen": "127.0.0.1:0", "flow": "echo" }));

    let wafer = wafer.start().await.expect("start the runtime");

    // Blocking, on a single-threaded runtime: no task runs between `start`
    // and this check, so neither the event nor the port can come late.
    logs_assert(|lines: &[&str]| {
        let event = lines
            .iter()
            .find(|line| line.contains(r#"event="listening""#))
            .ok_or("no `listening` event")?;
        let addr = event
            .split_whitespace()
            .find_map(|field| field.strip_prefix("addr="))
            .ok_or_else(|| format!("no address in {event:?}"))?;
        TcpStream::connect(addr)
            .map(drop)
            .map_err(|e| format!("cannot connect to {addr}: {e}"))
    });
    wafer.shutdown().await;
}

/// One error names every block that failed, sorted by name, each with its own
/// `Init` failure if it had one. The listener, which did start, is not in it.
#[tokio::test]
async fn every_block_that_fails_to_start_is_reported() {
    let (mut wafer, stopped) = runtime(json!({ "listen": "127.0.0.1:0", "flow": "echo" }));
    for (name, init_error) in [
        ("test/d", None),
        ("test/b", Some("no broker")),
        ("test/a", None),
        ("test/c", None),
    ] {
        wafer
            .register_block(name, Arc::new(Unstartable { name, init_error }))
            .expect("register a block");
    }

    let Err(err) = wafer.start().await else {
        panic!("the runtime started");
    };

    let RuntimeError::BlockStart(failed) = &err else {
        panic!("{err}");
    };
    let reported: Vec<_> = failed
        .iter()
        .map(|f| {
            (
                f.block.as_str(),
                f.error.message.as_str(),
                f.init_failure.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        reported,
        [
            ("test/a", "no upstream", None),
            (
                "test/b",
                "no upstream",
                Some("lifecycle init failed: Unavailable: no broker")
            ),
            ("test/c", "no upstream", None),
            ("test/d", "no upstream", None),
        ]
    );
    assert!(
        stopped.load(Ordering::SeqCst),
        "a failed start stops the blocks again"
    );
}
