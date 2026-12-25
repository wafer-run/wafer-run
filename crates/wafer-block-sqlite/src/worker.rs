//! Dedicated connection-worker thread (PERF-02).
//!
//! `rusqlite::Connection` is synchronous, so every operation previously ran
//! inline on a Tokio executor thread while holding a `Mutex<Connection>` —
//! blocking the async runtime and serializing all database access on one
//! lock. Instead, a dedicated worker thread now owns each connection and
//! callers queue closures to it: the async side only ever awaits a bounded
//! channel send and a `oneshot` reply, so no executor thread blocks on
//! SQLite I/O (the same role the batching worker plays for fastembed).
//!
//! One worker still processes its jobs strictly in order, which preserves
//! the previous mutex semantics exactly: anything that needed to happen
//! under one continuous lock hold (multi-statement DDL, transactions) is
//! expressed as ONE job that owns `&mut Connection` for its whole duration.
//! Cross-job atomicity never existed under the mutex either — each call took
//! its own lock — so nothing is lost by queueing.

use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, RecvTimeoutError},
        Arc,
    },
    thread::JoinHandle,
    time::Duration,
};

use parking_lot::Mutex;
use rusqlite::{Connection, InterruptHandle};
use tokio::sync::{mpsc, oneshot};

/// Upper bound on queued jobs per worker. A full queue applies backpressure
/// through the async `send` (callers suspend, they never block a thread) —
/// bounding the queue keeps an overload from turning into unbounded memory
/// growth behind a slow disk.
const QUEUE_CAP: usize = 256;

/// Error message used when the worker thread is gone (channel closed or a
/// pending reply was dropped, e.g. the job panicked the thread).
pub(crate) const WORKER_GONE: &str = "sqlite connection worker thread has terminated";

/// How long a dropped worker that writes may still work on what is queued.
///
/// Nobody waits for these jobs any more, but a write a caller handed over is
/// worth finishing. The time is that of the connection's busy timeout, so a
/// write that waits for another process's lock still gets its whole wait.
///
/// It adds to the ten seconds that the HTTP listener by default gives open
/// requests before the runtime is dropped, and the database and the vector
/// service each have one. So a stop where everything is busy to the end takes
/// 10 + 5 + 5 seconds. systemd allows 90 before it kills a process, Docker
/// only 10: there the limit has to be raised, or the listener's time lowered.
pub(crate) const WRITE_GRACE: Duration = Duration::from_secs(5);

/// [`WRITE_GRACE`] for a connection that only reads: a read whose caller is
/// gone is of no use to anybody.
pub(crate) const READ_GRACE: Duration = Duration::ZERO;

/// How long a dropped worker waits between two interrupts. One is not
/// enough: it ends the statement that is running, and a job can start another.
const INTERRUPT_EVERY: Duration = Duration::from_millis(10);

/// One queued unit of work, executed with exclusive access to the
/// connection. The closure is responsible for sending its own reply.
type Job = Box<dyn FnOnce(&mut Connection) + Send>;

/// Handle to a dedicated thread owning one `rusqlite::Connection`.
///
/// Dropping it closes the channel and waits until the connection is closed.
/// The worker gets the `grace` it was spawned with for the queued jobs; then
/// the running statement is interrupted, which SQLite rolls back, and the jobs
/// still queued are dropped. So once the handle is gone the connection is
/// closed, and a process that ends right after has let SQLite do its work at
/// close (the last connection to a file in WAL mode writes the log back into
/// the file).
pub(crate) struct ConnWorker {
    /// `None` only while the handle is being dropped.
    tx: Option<mpsc::Sender<Job>>,
    /// `None` only while the handle is being dropped.
    thread: Option<JoinHandle<()>>,
    /// Disconnects when the thread is done with its jobs. Behind a mutex only
    /// because a `Receiver` is not `Sync`.
    jobs_done: Mutex<Receiver<()>>,
    ending: Arc<Ending>,
    grace: Duration,
}

/// What a dropped [`ConnWorker`] tells its thread.
struct Ending {
    /// Start no further job.
    skip_jobs: AtomicBool,
    /// Interrupts the connection. The thread takes it out before it closes
    /// the connection, because an interrupt would stop SQLite's work at close.
    interrupt: Mutex<Option<InterruptHandle>>,
}

impl Drop for ConnWorker {
    fn drop(&mut self) {
        // The thread ends when the channel closes, so the sender goes first.
        drop(self.tx.take());
        let jobs_done = self.jobs_done.get_mut();
        let mut wait = self.grace;
        while let Err(RecvTimeoutError::Timeout) = jobs_done.recv_timeout(wait) {
            self.ending.skip_jobs.store(true, Ordering::Release);
            if let Some(interrupt) = self.ending.interrupt.lock().as_ref() {
                interrupt.interrupt();
            }
            wait = INTERRUPT_EVERY;
        }
        if let Some(thread) = self.thread.take() {
            // An error is a job's panic, which its caller was told about when
            // the job's reply never came.
            let _ = thread.join();
        }
    }
}

impl ConnWorker {
    /// Spawn a worker thread owning `conn`. `name` is the OS thread name
    /// (shows up in stack dumps / `ps -T`), `grace` the time the queued jobs
    /// get once the worker is dropped ([`WRITE_GRACE`], [`READ_GRACE`]).
    pub(crate) fn spawn(conn: Connection, name: &str, grace: Duration) -> Self {
        let (tx, mut rx) = mpsc::channel::<Job>(QUEUE_CAP);
        let (working, jobs_done) = std::sync::mpsc::channel::<()>();
        let ending = Arc::new(Ending {
            skip_jobs: AtomicBool::new(false),
            interrupt: Mutex::new(Some(conn.get_interrupt_handle())),
        });
        let told = Arc::clone(&ending);
        let thread = std::thread::Builder::new()
            .name(name.to_string())
            .spawn(move || {
                let mut conn = conn;
                while let Some(job) = rx.blocking_recv() {
                    if told.skip_jobs.load(Ordering::Acquire) {
                        break;
                    }
                    job(&mut conn);
                }
                // From here on nothing interrupts the connection. SQLite
                // forgets an earlier interrupt when the next statement starts.
                drop(told.interrupt.lock().take());
                if let Err(e) = conn.query_row("SELECT 1", [], |_| Ok(())) {
                    tracing::warn!(error = %e, "sqlite connection fails before its close");
                }
                drop(working);
            })
            .expect("failed to spawn sqlite connection worker thread");
        Self {
            tx: Some(tx),
            thread: Some(thread),
            jobs_done: Mutex::new(jobs_done),
            ending,
            grace,
        }
    }

    /// Run `f` on the worker thread and await its result.
    ///
    /// `Err(())` means the worker is gone — the channel is closed or the
    /// reply sender was dropped (a panicking job kills its worker; queued
    /// and later jobs then fail here instead of hanging). Callers map this
    /// to their own error type via [`WORKER_GONE`].
    pub(crate) async fn run<T, F>(&self, f: F) -> Result<T, ()>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> T + Send + 'static,
    {
        let (respond, rx) = oneshot::channel();
        let job: Job = Box::new(move |conn| {
            // The receiver may have been dropped (caller cancelled); the
            // job still ran to completion, matching mutex-era semantics
            // where a cancelled future could not undo an executed call.
            let _ = respond.send(f(conn));
        });
        let tx = self.tx.as_ref().ok_or(())?;
        tx.send(job).await.map_err(|_| ())?;
        rx.await.map_err(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{Arc, OnceLock},
        time::Duration,
    };

    use rusqlite::trace::{TraceEvent, TraceEventCodes};

    use super::*;

    /// Generous CI-safe bound: operations complete immediately when correct;
    /// a hit means a deadlock/lost-reply regression, not slowness.
    const TEST_TIMEOUT: Duration = Duration::from_secs(30);

    async fn run_with_timeout<T, F>(worker: &ConnWorker, f: F) -> Result<T, ()>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> T + Send + 'static,
    {
        tokio::time::timeout(TEST_TIMEOUT, worker.run(f))
            .await
            .expect("ConnWorker::run timed out — worker deadlocked or lost the reply")
    }

    fn mem_worker() -> ConnWorker {
        ConnWorker::spawn(
            Connection::open_in_memory().expect("open in-memory"),
            "sqlite-test",
            WRITE_GRACE,
        )
    }

    /// Never ends by itself.
    const ENDLESS: &str =
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n) SELECT max(i) FROM n";

    /// Hand `job` to `worker` for a caller that does not wait for it.
    fn enqueue(worker: &ConnWorker, job: impl FnOnce(&mut Connection) + Send + 'static) {
        let tx = worker.tx.as_ref().expect("the worker is not dropped");
        assert!(tx.try_send(Box::new(job)).is_ok(), "the queue has room");
    }

    /// Drop `worker` and return how long that took. A drop that hangs fails
    /// the test instead of holding it up.
    fn time_to_drop(worker: ConnWorker) -> Duration {
        let (dropped, wait) = std::sync::mpsc::channel();
        let start = std::time::Instant::now();
        std::thread::spawn(move || {
            drop(worker);
            let _ = dropped.send(());
        });
        wait.recv_timeout(TEST_TIMEOUT)
            .expect("the drop waits for a query that does not end");
        start.elapsed()
    }

    /// The queries of a worker that reads end at once when it is dropped, the
    /// queued ones too.
    #[test]
    fn a_dropped_reader_does_not_wait_for_its_queries() {
        let conn = Connection::open_in_memory().expect("open in-memory");
        let worker = ConnWorker::spawn(conn, "sqlite-test", READ_GRACE);
        for _ in 0..50 {
            enqueue(&worker, |conn| {
                conn.query_row(ENDLESS, [], |r| r.get::<_, i64>(0))
                    .expect_err("interrupted");
            });
        }
        let took = time_to_drop(worker);
        assert!(took < Duration::from_secs(2), "{took:?}");
    }

    /// A worker that writes finishes what it can in its grace. A write that
    /// takes longer is rolled back, what is queued behind it does not run, and
    /// the close still leaves everything written before in the one file.
    #[test]
    fn a_dropped_writer_ends_after_its_grace_and_closes_the_file() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("wafer-sqlite-worker-{nonce}"));
        std::fs::create_dir(&dir).expect("a folder");
        let path = dir.join("app.db");
        let conn = Connection::open(&path).expect("open");
        // Not synchronous: the queued rows fit in the grace on a slow disk too.
        conn.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=OFF; CREATE TABLE t (v INTEGER)",
        )
        .expect("set up");

        let grace = Duration::from_secs(1);
        let worker = ConnWorker::spawn(conn, "sqlite-test", grace);
        for i in 0..20 {
            enqueue(&worker, move |conn| {
                conn.execute("INSERT INTO t (v) VALUES (?1)", [i]).unwrap();
            });
        }
        for _ in 0..50 {
            enqueue(&worker, |conn| {
                let endless = format!("INSERT INTO t (v) {ENDLESS}");
                let tx = conn.transaction().expect("begin");
                tx.execute("INSERT INTO t (v) VALUES (-1)", []).unwrap();
                tx.execute(&endless, []).expect_err("interrupted");
            });
        }
        let took = time_to_drop(worker);
        assert!(took >= grace, "{took:?}");
        assert!(took < grace + Duration::from_secs(2), "{took:?}");

        let left: Vec<_> = std::fs::read_dir(&dir)
            .expect("list the folder")
            .map(|entry| entry.expect("an entry").file_name())
            .collect();
        assert_eq!(left, ["app.db"], "the log is written back and removed");
        let (rows, least): (i64, i64) = Connection::open(&path)
            .expect("open again")
            .query_row("SELECT count(*), min(v) FROM t", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .expect("count");
        assert_eq!((rows, least), (20, 0));
        std::fs::remove_dir_all(&dir).expect("remove the folder");
    }

    #[tokio::test]
    async fn runs_jobs_in_order_on_one_connection() {
        let worker = mem_worker();
        run_with_timeout(&worker, |conn| {
            conn.execute_batch("CREATE TABLE t (v INTEGER)").unwrap();
        })
        .await
        .expect("ddl job");
        run_with_timeout(&worker, |conn| {
            conn.execute("INSERT INTO t (v) VALUES (7)", []).unwrap();
        })
        .await
        .expect("insert job");
        let v: i64 = run_with_timeout(&worker, |conn| {
            conn.query_row("SELECT v FROM t", [], |r| r.get(0)).unwrap()
        })
        .await
        .expect("select job");
        assert_eq!(v, 7, "jobs must observe earlier jobs' effects in order");
    }

    /// A panicking job kills its worker; the in-flight caller and all later
    /// callers get `Err(())`, never a hang.
    #[tokio::test]
    async fn dead_worker_errors_instead_of_hanging() {
        let worker = mem_worker();
        let res = tokio::time::timeout(
            TEST_TIMEOUT,
            worker.run(|_conn| -> () { panic!("job dies") }),
        )
        .await
        .expect("must not hang");
        assert!(res.is_err(), "in-flight job on dying worker must error");

        let res = tokio::time::timeout(TEST_TIMEOUT, worker.run(|_conn| ()))
            .await
            .expect("must not hang");
        assert!(res.is_err(), "later jobs on a dead worker must error");
    }

    /// Dropping the worker still answers the jobs that are queued: it drains
    /// the channel before it exits (no lost work). The first job holds the
    /// others in the queue until the drop has begun, which closes the channel.
    #[test]
    fn drop_after_enqueue_still_answers_queued_jobs() {
        let worker = mem_worker();
        let channel = worker.tx.as_ref().expect("not dropped").downgrade();
        enqueue(&worker, move |_conn| {
            while channel.upgrade().is_some() {
                std::thread::yield_now();
            }
        });
        let (answer, answers) = std::sync::mpsc::channel();
        for i in 0..3 {
            let answer = answer.clone();
            enqueue(&worker, move |_conn| answer.send(i).expect("a listener"));
        }
        drop(answer);
        time_to_drop(worker);
        assert_eq!(answers.iter().collect::<Vec<i32>>(), [0, 1, 2]);
    }

    /// Nothing can interrupt the connection any more when the worker runs its
    /// last statement, the one that makes SQLite forget earlier interrupts:
    /// one that came later would stop SQLite's work at close.
    #[test]
    fn the_interrupt_handle_is_gone_before_the_last_statement() {
        static ENDING: OnceLock<Arc<Ending>> = OnceLock::new();
        static HANDLE_GONE: Mutex<Vec<bool>> = Mutex::new(Vec::new());

        let worker = mem_worker();
        assert!(ENDING.set(Arc::clone(&worker.ending)).is_ok());
        enqueue(&worker, |conn| {
            conn.trace_v2(
                TraceEventCodes::SQLITE_TRACE_STMT,
                Some(|_event: TraceEvent<'_>| {
                    let ending = ENDING.get().expect("set above");
                    HANDLE_GONE.lock().push(ending.interrupt.lock().is_none());
                }),
            )
            .expect("trace the connection");
        });
        time_to_drop(worker);
        assert_eq!(*HANDLE_GONE.lock(), [true]);
    }

    /// Concurrent callers all get their own results back (reply routing).
    #[tokio::test(flavor = "multi_thread")]
    async fn concurrent_jobs_route_replies_to_their_callers() {
        let worker = Arc::new(mem_worker());
        let mut handles = Vec::new();
        for i in 0..32_i64 {
            let w = Arc::clone(&worker);
            handles.push(tokio::spawn(async move { w.run(move |_conn| i).await }));
        }
        for (i, h) in handles.into_iter().enumerate() {
            let got = tokio::time::timeout(TEST_TIMEOUT, h)
                .await
                .expect("must not hang")
                .expect("task join");
            assert_eq!(got, Ok(i as i64));
        }
    }
}
