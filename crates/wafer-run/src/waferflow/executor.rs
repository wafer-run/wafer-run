//! WaferFlow executor: walks a compiled flow plan and dispatches each step
//! to its block, including `each` (per-item fan-out) and `parallel`
//! (concurrent branches) composition.
//!
//! All per-step decisions — block resolution, config parsing, expression
//! parsing, jump-target lookup — are precomputed at seal time into a
//! [`CompiledFlow`] (see [`super::plan`], PERF-03); this module only
//! evaluates them.
//!
//! # Step semantics
//!
//! For every step, in order:
//!
//! 1. **`parallel`** (if present): each branch's steps run sequentially
//!    against a *snapshot* of the accumulator; branches run concurrently
//!    with each other. After all branches complete, every accumulator entry
//!    a branch wrote is merged back (step ids are validated unique across
//!    branches, so the merge is conflict-free). Branches cannot see sibling
//!    outputs — only state from before the parallel step plus their own.
//!    Error rule: **all branches are awaited to completion, then the first
//!    failure in branch declaration order wins** — completion timing never
//!    influences which error is reported. Branch-local `Message` mutations
//!    and bodies are discarded at the join; only accumulator entries merge.
//!    `next` routing inside a branch step is rejected with an error (branch
//!    steps run strictly in order).
//! 2. **`each`** (if present): the expression is resolved against the
//!    accumulator and must yield an array. The step's block then runs once
//!    per item, sequentially in input order, with `$.each.item` and
//!    `$.each.index` bound for the duration of the iteration. A failing
//!    item fails the step fail-fast (later items are not invoked) under
//!    `on_error = "stop"`; under `on_error = "continue"` the failed item's
//!    result is `null` and the fan-out goes on. Without an `input` template the item itself
//!    is the block's input body. The step's accumulator entry (and the
//!    pipeline body) is the array of per-item outputs; the transient `each`
//!    binding is removed afterwards.
//! 3. Otherwise the step's block runs once: data-pipeline mode when the
//!    step has an `input` template (output recorded in the accumulator),
//!    middleware mode when it doesn't (message passes through).
//!
//! The step budget is charged once per step visit plus once per fan-out
//! item, shared across concurrent branches.
//!
//! # Flow transfer
//!
//! A `next` entry naming a `flow` hands the message, the current body and
//! the record of what responding steps wrote to that flow, which runs in
//! place of the rest of this one. The flows a request passes through form
//! one [`TransferChain`]: its step counter, cancellation flag and deadline
//! carry across every transfer, and each flow entered can only tighten them
//! — its `max_steps` caps the chain's running step count and its timeout,
//! counted from when it is entered, can only bring the deadline forward.
//! Every flow visit charges at least one step before it can transfer, so a
//! cycle of transfers ends with `ResourceExhausted` once the smallest
//! `max_steps` on it is spent. The runner drives the chain as a loop
//! ([`crate::Wafer`]'s `run_plan`), so a transfer never nests a call.
//!
//! The deadline is checked before every step and fan-out item, and handed
//! to each block's context; a block that is already running is not
//! interrupted.
//!
//! # Body ownership
//!
//! The pipeline body is an `Arc<Vec<u8>>` (PERF-03): handing it to a block
//! shares the buffer and clones the bytes lazily — only if the block
//! actually reads its input — and a middleware (`Continue`) step restores
//! the original body for the next step without ever having copied it.
//! Parallel branches snapshot the body with an `Arc` clone. Mutations
//! (pipeline outputs, `each` items) replace the `Arc` wholesale.
//!
//! # Response meta across steps
//!
//! A responding step's meta is laid over the flow message with the rules in
//! [`super::response_meta`]: a header replaces the message's header of the
//! same name (case-insensitively), `Vary` values are unioned, a security
//! header such as `X-Frame-Options` or `Content-Security-Policy` keeps the
//! stricter of the two values, and a cookie
//! replaces the message's cookie of the same name, `Path` and `Domain` —
//! never an unrelated cookie that happens to share its `resp.set_cookie.*`
//! key.
//!
//! A responding step replaces the flow's body, so what an earlier responder
//! said of its own body is removed before the step's meta is laid over:
//! - the body hints, the `resp.stream` marker and `resp.content_length`: a
//!   streamed terminal never leads with another step's declared length;
//! - when the step has a body, a status that allows none (204, 205 or 304,
//!   see `wafer_block::http_codec::status_allows_body`): the body is sent,
//!   with the step's own status or 200. A stream that has begun counts as a
//!   body, also when its first chunk is empty, and so does the array an
//!   `each` step leaves.
//!
//! Otherwise a status stays until a later step sets its own. A step that
//! answers 404 followed by one that only renders the page is a 404, and a
//! step that answers 204 followed by a middleware, or by a step that answers
//! without a body, is a 204.
//!
//! # Short-circuit terminals keep the middleware's response headers
//!
//! A flow that stops early — a step's `Error` under `on_error = "stop"`, a
//! step's `Halt` or `Drop`, or an error the executor raises itself (budget,
//! deadline, a failing `next` condition, an unresolvable input, a missing
//! block or transfer target) — returns that terminal with the middleware's
//! response headers and cookies carried onto it. Carried: the
//! `resp.header.*` and `resp.set_cookie.*` entries on the flow message at the
//! moment the flow stopped that a middleware step (`Continue`) left there, or
//! that the flow's inbound message carried — CORS, security headers, a
//! refreshed session cookie — after any middleware overwrote or removed one.
//! Not carried:
//! - what a responding step wrote (its headers and cookies describe a
//!   response the flow discarded: a static file's year-long `Cache-Control`
//!   must not cache a 500, a login step's session cookie must not be set on a
//!   failed request), unless a later middleware rewrote the entry. Where a
//!   responder overwrote a middleware's header or cookie, the middleware's
//!   entry is carried in its place: CORS's `Vary: Origin` survives an asset
//!   step's `Vary: Accept-Encoding`, `X-Frame-Options` reverts to the
//!   security-headers value;
//! - body-describing headers (`Content-*`, `ETag`, `Last-Modified`,
//!   `Location`, `Accept-Ranges`) and `resp.status` / `resp.content_type`,
//!   whatever set them: the terminal has its own body;
//! - the stopping step's own partial output — an erroring block's streamed
//!   `Meta` events are discarded with its partial body, and its `Continue`
//!   message is never applied;
//! - a parallel branch's message changes, discarded at the join (see step
//!   semantics).
//!
//! A step whose output carries response meta no transport can send (an
//! invalid status, header name, or a header, cookie or content-type value
//! with a control or non-ASCII character — see
//! `wafer_block::http_codec::classify_response_meta`) fails with `Internal`,
//! whatever `on_error` says, before any of its meta is applied: the flow
//! stops with the middleware's headers carried as above, so a malformed
//! value never displaces a valid one.
//!
//! The terminal's own entries are laid over the carried ones with the same
//! rules as a responding step's, so the terminal wins, `Vary` is unioned and
//! a security header keeps the stricter value.
//! A flow transfer (`next` to another flow) hands the target the message and
//! the record of what responding steps wrote, so the target's boundary
//! applies the same rule; a transfer to an unknown flow errors with the
//! carried headers.
//!
//! # Streamed responses
//!
//! A flow that runs out of steps answers with its last body and the flow
//! message's `resp.*` entries — collected. One step's response is not
//! collected: the **terminal step**'s, when it streams. The terminal step is
//! a top-level step with no `next` and nothing after it — the last step, or
//! one a `next` jumped to — and no `each` or `parallel` (a fan-out's body is
//! assembled from several outputs). A step with `next` entries is never
//! terminal: flow validation gives every `next` list a default entry naming
//! a step or a flow, so the step always routes on, and its conditions are
//! evaluated against its output, which must be collected first. A transfer
//! target's terminal step is terminal for the chain.
//!
//! When the terminal step's output declares streaming in its leading meta
//! (`wafer_block::http_codec::declares_streaming`: the `resp.stream` marker,
//! or a `text/event-stream` / `application/octet-stream` content type) and a
//! body chunk follows, the flow answers with that stream as it is produced:
//! - the leading meta is checked and laid over the flow message exactly as a
//!   collected response's meta is (unsendable meta fails the flow closed,
//!   as above, and cancels the producer; the overlay rules apply), and the
//!   flow's response leads with the message's `resp.*` entries — the same
//!   ones a collected terminal carries, so middleware CORS and security
//!   headers are on it — followed by the step's chunks and terminal;
//! - the stream is the step's own: backpressure reaches the producer, and
//!   dropping the flow's output cancels it;
//! - after its first chunk, the flow decides what the producer's events
//!   mean, with one rule for every consumer — a streaming transport that has
//!   sent the head, or a caller that collects the whole response: the head
//!   is final, so `Meta` after the first chunk and the meta of the
//!   `Complete` are dropped (logged), never laid over the head — a producer
//!   cannot loosen a security header after it either; an `Error` terminal
//!   reaches the caller as a stream event (not as a flow error, and whatever
//!   `on_error` says) carrying the middleware's response headers as a
//!   short-circuit error does (an error whose own meta cannot be sent
//!   becomes `Internal`); and a `Halt`, `Drop` or `Continue` — which cannot
//!   follow a body — becomes such an `Internal` error;
//! - the first chunk may be an empty one: the head is final there too,
//!   whatever its status. So when a step streams a 304, an empty chunk and
//!   then a `Complete` with an `ETag`, the `ETag` is not sent. Outside a flow
//!   it is: `wafer_block::http_codec::open_response` reads on to the first
//!   byte, or the end, under a status that allows no body;
//! - the `block_end` span of the step and the `flow_end` hook of every flow
//!   of the chain fire when the head is known — the leading meta and first
//!   chunk read — not when the body ends. The flow's timeout is checked
//!   before each step: it does not bound a running step, its head or its
//!   body, streamed or collected.
//!
//! Any other terminal step output — no streaming declaration, or a terminal
//! before any body — is collected as every other step's is.

use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
};

use wafer_block::{
    core_types::*,
    http_codec::{declares_streaming, InvalidResponseMeta},
    streams::{
        input::InputStream,
        output::{BufferedResponse, OutputStream, TerminalNotResponse},
    },
    StreamEvent,
};
use wafer_flow::{Accumulator, OnError};

use super::{
    plan::{CompiledBranch, CompiledEach, CompiledFlow, CompiledStep, NextTarget},
    response_meta,
};
use crate::{
    platform::{BoxFuture, Instant},
    runtime::{runner::FlowPlan, Wafer},
};

/// The limits and counters one request's chain of flows shares (see the
/// module docs): the first flow run and every flow it transfers to.
pub(crate) struct TransferChain {
    /// Set once the deadline passes; handed to every block context.
    cancelled: Arc<AtomicBool>,
    /// Steps charged so far, across the chain and its concurrent branches.
    steps_used: AtomicUsize,
    /// The smallest `max_steps` of the flows entered so far.
    max_steps: usize,
    /// The earliest deadline of the flows entered so far.
    deadline: Option<Instant>,
}

impl TransferChain {
    /// A chain no flow has entered yet: nothing charged, no limits.
    pub(crate) fn new() -> Self {
        Self {
            cancelled: Arc::new(AtomicBool::new(false)),
            steps_used: AtomicUsize::new(0),
            max_steps: usize::MAX,
            deadline: None,
        }
    }

    /// Enter `flow` at `now`: tighten the chain's limits by the flow's own.
    pub(crate) fn enter(&mut self, flow: &CompiledFlow, now: Instant) {
        self.max_steps = self.max_steps.min(flow.max_steps);
        // A flow timeout is at most `wafer_flow::MAX_FLOW_TIMEOUT` (24h) by
        // construction, so adding it to the current instant cannot overflow.
        if let Some(own) = flow.timeout.map(|t| now + t) {
            self.deadline = Some(self.deadline.map_or(own, |chain| chain.min(own)));
        }
    }
}

/// How one flow of a [`TransferChain`] ended.
pub(crate) enum FlowOutcome<'w> {
    /// The chain's terminal.
    Done(OutputStream),
    /// The flow handed control to another flow, which runs next.
    Transfer(Transfer<'w>),
}

/// What a flow hands the flow it transfers to.
pub(crate) struct Transfer<'w> {
    /// The target flow's plan.
    pub(crate) plan: FlowPlan<'w>,
    /// The transferring flow's message.
    pub(crate) msg: Message,
    /// The transferring flow's current body: the target's input.
    pub(crate) body: Vec<u8>,
    /// The `msg` entries responding steps wrote (see the module docs).
    pub(crate) responder_record: response_meta::ResponderRecord,
}

/// Immutable per-execution context shared by every step (and every parallel
/// branch) of one flow run.
struct StepEnv<'a> {
    flow: &'a CompiledFlow,
    wafer: &'a Wafer,
    chain: &'a TransferChain,
}

/// Mutable execution state owned by one sequential strand of the flow (the
/// main step list, or one parallel branch).
struct ExecState {
    acc: Accumulator,
    body: Arc<Vec<u8>>,
    msg: Message,
    /// The `msg` response headers and cookies a responding step wrote and
    /// no middleware has rewritten since, each with the middleware entries
    /// it displaced — what a short-circuit terminal carries in its place
    /// (see the module docs).
    responder_record: response_meta::ResponderRecord,
}

/// How a single block invocation concluded (when it did not short-circuit
/// the flow).
enum InvocationOutcome {
    /// The block produced a `Response`; `ExecState::body` holds it.
    Responded,
    /// The block was middleware (`Continue`), and `ExecState::body` holds
    /// its input; or it errored under `on_error = "continue"`, and the body
    /// is empty.
    NoOutput,
}

/// What a step does with its block's output (see the module docs, "Streamed
/// responses").
#[derive(Clone, Copy)]
enum ResponseMode {
    /// Collect it to its terminal: every step but the flow's terminal one.
    Collect,
    /// Forward it as the flow's response, unbuffered, when its leading meta
    /// declares streaming and a body chunk follows; collect it otherwise.
    /// Only the terminal step of the main step list.
    ForwardStream,
}

/// A step block's output, as the dispatch scaffold hands it back.
enum StepOutput {
    /// Collected to its terminal.
    Collected(Result<BufferedResponse, TerminalNotResponse>),
    /// A [`ResponseMode::ForwardStream`] output that declared streaming:
    /// its leading meta, taken off the stream, and the stream, positioned
    /// on its first body chunk.
    Streaming {
        meta: Vec<MetaEntry>,
        output: OutputStream,
    },
}

/// A terminal that ends the flow where it is. Kept typed until the flow
/// boundary so [`ShortCircuit::into_output`] can carry the flow's response
/// headers onto it (see the module docs).
enum ShortCircuit {
    /// A step failed under `on_error = "stop"`, or the executor raised an
    /// error of its own.
    Error(WaferError),
    /// A step produced a response and asked the flow to stop.
    Halt(BufferedResponse),
    /// A step dropped the request; carries the drop's response meta.
    Drop(Vec<MetaEntry>),
    /// The terminal step's streamed response: the step's stream positioned
    /// on its first body chunk, its leading meta already laid over the flow
    /// message. `step` names the step for errors after the head.
    Stream { output: OutputStream, step: String },
}

impl ShortCircuit {
    /// The flow's terminal: this short-circuit laid over the middleware
    /// response headers of `state`'s message (see the module docs).
    fn into_output(self, state: &ExecState) -> OutputStream {
        let with_carried = |own: Vec<MetaEntry>| {
            let mut meta = response_meta::carried(&state.msg.meta, &state.responder_record);
            response_meta::overlay(&mut meta, own);
            meta
        };
        match self {
            Self::Error(mut err) => {
                err.meta = with_carried(std::mem::take(&mut err.meta));
                OutputStream::error(err)
            }
            Self::Halt(buf) => OutputStream::from_buffered_response(BufferedResponse {
                body: buf.body,
                meta: with_carried(buf.meta),
            }),
            Self::Drop(meta) => OutputStream::drop_request_with_meta(with_carried(meta)),
            // Not a short-circuit of the response: the step completed the
            // flow, so the response carries the whole flow message's
            // response meta, exactly as a buffered terminal does.
            // After the head, the producer's events are rewritten by one
            // rule (see the module docs, "Streamed responses").
            Self::Stream { mut output, step } => {
                let carried = response_meta::carried(&state.msg.meta, &state.responder_record);
                output.rewrite_produced(after_head(carried, step));
                output.prepend(
                    response_meta_of(&state.msg)
                        .into_iter()
                        .map(StreamEvent::Meta),
                );
                output
            }
        }
    }
}

/// What the events of a streamed terminal step's response become after its
/// head (see the module docs, "Streamed responses"): chunks and the end of
/// the body pass, late meta is dropped, and an error — the producer's own,
/// or one for a terminal that cannot follow a body — carries the
/// middleware's response headers (`carried`), as a short-circuit error does.
fn after_head(
    carried: Vec<MetaEntry>,
    step: String,
) -> impl FnMut(StreamEvent) -> Option<StreamEvent> + Send + Sync + 'static {
    move |event| {
        let error = match event {
            StreamEvent::Chunk(_) => return Some(event),
            StreamEvent::Meta(entry) => {
                tracing::warn!(
                    key = %entry.key,
                    "{step}: response meta after the first body chunk is dropped: the head is \
                     final"
                );
                return None;
            }
            StreamEvent::Complete { meta } => {
                if !meta.is_empty() {
                    tracing::warn!(
                        entries = meta.len(),
                        "{step}: trailing response meta of a streamed response is dropped: the \
                         head is final"
                    );
                }
                return Some(StreamEvent::Complete { meta: Vec::new() });
            }
            StreamEvent::Error(err) => match response_meta::first_unsendable(&err.meta) {
                None => *err,
                Some(invalid) => WaferError::new(
                    ErrorCode::Internal,
                    format!("{step} produced unsendable response meta: {invalid}"),
                ),
            },
            StreamEvent::Halt { .. } | StreamEvent::Drop { .. } | StreamEvent::Continue(_) => {
                WaferError::new(
                    ErrorCode::Internal,
                    format!("{step} ended its streamed response with a terminal that cannot follow a body"),
                )
            }
        };
        let mut meta = carried.clone();
        response_meta::overlay(&mut meta, error.meta);
        Some(StreamEvent::Error(Box::new(WaferError { meta, ..error })))
    }
}

/// The flow's response meta: the `resp.*` entries of the flow message, which
/// the HTTP codec renders as the status, content type, headers and cookies.
/// A flow that runs out of steps answers its last body with them as trailing
/// meta; a streamed terminal step's response leads with them.
fn response_meta_of(msg: &Message) -> Vec<MetaEntry> {
    msg.meta
        .iter()
        .filter(|e| e.key.starts_with("resp."))
        .cloned()
        .collect()
}

/// Take the body buffer out of its `Arc` for a consumer that needs owned
/// bytes (flow transfer, terminal response). Zero-copy when the executor is
/// the sole holder — the common case — and a clone otherwise.
fn unwrap_body(body: Arc<Vec<u8>>) -> Vec<u8> {
    Arc::try_unwrap(body).unwrap_or_else(|arc| (*arc).clone())
}

/// Execute a compiled WaferFlow plan.
///
/// Each step receives the previous step's output as its input (data pipeline mode
/// when the step has an `input` template) or passes the message through (middleware
/// mode when no `input` is specified). Steps carrying `each` fan out over an
/// array; steps carrying `parallel` run their branches concurrently first —
/// see the module docs for the precise semantics.
///
/// Short-circuits on a step's Error (under `on_error = "stop"`), Halt or Drop
/// terminal, carrying the middleware's response headers onto it (see the
/// module docs). A taken `next` entry naming a flow ends this flow with a
/// [`FlowOutcome::Transfer`] to it. `chain` must have entered `flow`;
/// `responder_record` is the record of the `msg` entries a responding step
/// already wrote: empty for the chain's first flow, the transferring flow's
/// record after a transfer.
pub(crate) async fn execute<'w>(
    flow: &CompiledFlow,
    msg: Message,
    input: InputStream,
    wafer: &'w Wafer,
    chain: &TransferChain,
    responder_record: response_meta::ResponderRecord,
) -> FlowOutcome<'w> {
    let mut acc = Accumulator::new();

    // Collect initial input bytes; in pipeline mode also parse them into
    // the accumulator's `$.input` entry (flag precomputed at seal).
    let body = match input.collect_to_bytes().await {
        Ok(body) => body,
        Err(e) => return FlowOutcome::Done(OutputStream::error(e)),
    };
    if flow.uses_accumulator {
        let input_val = match serde_json::from_slice::<serde_json::Value>(&body) {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(error = %e, "flow input is not valid JSON, defaulting to null");
                serde_json::Value::Null
            }
        };
        acc.set("input", input_val);
    }

    let env = StepEnv { flow, wafer, chain };
    let mut state = ExecState {
        acc,
        body: Arc::new(body),
        msg,
        responder_record,
    };

    let steps = &flow.steps;
    let mut current = 0;
    let mut routed = false;

    while current < steps.len() {
        let step = &steps[current];

        // The step that ends the flow — no `next` to route on, and nothing
        // after it: the last step, or one a `next` jumped to (which ends the
        // flow too, see `routed` below) — may forward its block's streamed
        // response. A fan-out or a parallel step collects: its body is
        // assembled from several outputs. (See the module docs.)
        let terminal = step.next.is_none()
            && (routed || current + 1 == steps.len())
            && step.each.is_none()
            && step.parallel.is_none();
        let mode = if terminal {
            ResponseMode::ForwardStream
        } else {
            ResponseMode::Collect
        };

        if let Err(short_circuit) = run_step(&env, step, &mut state, mode).await {
            return FlowOutcome::Done(short_circuit.into_output(&state));
        }

        // --- Advance ---
        if let Some(next_entries) = &step.next {
            let mut jumped = false;
            for entry in next_entries {
                let should_take = match &entry.when {
                    None => true,
                    Some((condition, compiled)) => match compiled.eval(&state.acc) {
                        Ok(taken) => taken,
                        // COR-03: a condition that fails to evaluate at runtime
                        // (a missing/undefined reference or a type error) is an
                        // authoring or data error — surface it as a typed flow
                        // error instead of silently swallowing it to `false`,
                        // which would route to a different branch and make the
                        // mistake look like a valid business decision. (An
                        // explicit JSON `null` still evaluates to `false` by
                        // design in the expression layer; only genuine
                        // evaluation errors reach here.)
                        Err(e) => {
                            return FlowOutcome::Done(
                                ShortCircuit::Error(WaferError::new(
                                    ErrorCode::InvalidArgument,
                                    format!(
                                        "flow '{}' step '{}': condition '{condition}' failed \
                                         to evaluate: {e}",
                                        flow.id, step.id
                                    ),
                                ))
                                .into_output(&state),
                            );
                        }
                    },
                };
                if should_take {
                    match &entry.target {
                        NextTarget::Step(idx) => {
                            current = *idx;
                            jumped = true;
                            routed = true;
                        }
                        NextTarget::MissingStep(target_step) => {
                            return FlowOutcome::Done(
                                ShortCircuit::Error(WaferError::new(
                                    ErrorCode::Unimplemented,
                                    format!("next target step '{target_step}' does not exist"),
                                ))
                                .into_output(&state),
                            );
                        }
                        NextTarget::Flow(target_flow) => {
                            // Flow transfer: the target runs with this flow's
                            // message and responder record, so its own
                            // boundary carries the middleware's response
                            // headers.
                            let Some(plan) = wafer.flow_plan(target_flow) else {
                                return FlowOutcome::Done(
                                    ShortCircuit::Error(crate::runtime::runner::flow_not_found(
                                        target_flow,
                                    ))
                                    .into_output(&state),
                                );
                            };
                            return FlowOutcome::Transfer(Transfer {
                                plan,
                                msg: state.msg,
                                body: unwrap_body(state.body),
                                responder_record: state.responder_record,
                            });
                        }
                        // Entry with neither `step` nor `flow`: taking it ends
                        // routing without jumping (sequential advance below).
                        NextTarget::None => {}
                    }
                    break;
                }
            }
            if !jumped {
                current += 1;
                routed = false;
            }
        } else if routed {
            break;
        } else {
            current += 1;
        }
    }

    // Terminal result — respond with the last accumulated body, carrying the
    // flow message's response meta so the HTTP listener can set the
    // content type, status, headers and cookies.
    let resp_meta = response_meta_of(&state.msg);
    FlowOutcome::Done(OutputStream::respond_with_meta(
        unwrap_body(state.body),
        resp_meta,
    ))
}

/// Charge one unit of the chain's step budget; error once it is exhausted.
fn check_budget(env: &StepEnv<'_>) -> Result<(), ShortCircuit> {
    if env.chain.steps_used.fetch_add(1, Ordering::Relaxed) >= env.chain.max_steps {
        return Err(ShortCircuit::Error(WaferError::new(
            ErrorCode::ResourceExhausted,
            format!(
                "max steps ({}) exceeded in flow '{}'",
                env.chain.max_steps, env.flow.id
            ),
        )));
    }
    Ok(())
}

/// Fail fast when the flow has been cancelled or its deadline has passed.
fn check_cancel_deadline(env: &StepEnv<'_>) -> Result<(), ShortCircuit> {
    if env.chain.cancelled.load(Ordering::Relaxed) {
        return Err(ShortCircuit::Error(WaferError::new(
            ErrorCode::Cancelled,
            "flow cancelled",
        )));
    }
    if let Some(dl) = env.chain.deadline {
        if Instant::now() >= dl {
            env.chain.cancelled.store(true, Ordering::Relaxed);
            return Err(ShortCircuit::Error(WaferError::new(
                ErrorCode::DeadlineExceeded,
                format!("flow '{}' timed out", env.flow.id),
            )));
        }
    }
    Ok(())
}

/// Execute one step: parallel branches first (if any), then the step's own
/// block — fanned out per item when `each` is present. `Err` carries the
/// terminal that ends the whole flow. `mode` applies to a single invocation
/// only: a fan-out always collects.
///
/// Returns a boxed future ([`BoxFuture`]) to break the async-recursion cycle
/// step → parallel branch → step at the signature level.
fn run_step<'a>(
    env: &'a StepEnv<'a>,
    step: &'a CompiledStep,
    state: &'a mut ExecState,
    mode: ResponseMode,
) -> BoxFuture<'a, Result<(), ShortCircuit>> {
    Box::pin(async move {
        check_budget(env)?;
        check_cancel_deadline(env)?;

        if let Some(branches) = &step.parallel {
            run_parallel(env, branches, state).await?;
        }

        if let Some(each) = &step.each {
            run_each(env, step, each, state).await
        } else {
            let is_pipeline = step.input.is_some();
            let outcome = run_invocation(env, step, state, mode).await?;
            if is_pipeline {
                let output = match outcome {
                    InvocationOutcome::Responded => {
                        serde_json::from_slice(&state.body).unwrap_or(serde_json::Value::Null)
                    }
                    InvocationOutcome::NoOutput => serde_json::Value::Null,
                };
                state.acc.set(&step.id, output);
            }
            Ok(())
        }
    })
}

/// Run a step's block once per item of the array `each` resolves to,
/// sequentially in input order, with `$.each.item` / `$.each.index` bound.
/// Records the ordered results array under the step id and as the body.
async fn run_each(
    env: &StepEnv<'_>,
    step: &CompiledStep,
    each: &CompiledEach,
    state: &mut ExecState,
) -> Result<(), ShortCircuit> {
    let items = match each.path.resolve(&state.acc) {
        Ok(serde_json::Value::Array(items)) => items,
        Ok(other) => {
            return Err(ShortCircuit::Error(WaferError::new(
                ErrorCode::InvalidArgument,
                format!(
                    "each expression '{}' in step '{}' must resolve to an array, got {other}",
                    each.raw, step.id
                ),
            )));
        }
        Err(e) => {
            return Err(ShortCircuit::Error(WaferError::new(
                ErrorCode::InvalidArgument,
                format!(
                    "each expression '{}' in step '{}' failed to resolve: {e}",
                    each.raw, step.id
                ),
            )));
        }
    };

    let mut results = Vec::with_capacity(items.len());
    for (index, item) in items.into_iter().enumerate() {
        check_budget(env)?;
        check_cancel_deadline(env)?;

        // Without an input template, the item itself is the block's input.
        if step.input.is_none() {
            match serde_json::to_vec(&item) {
                Ok(bytes) => state.body = Arc::new(bytes),
                Err(e) => {
                    return Err(ShortCircuit::Error(WaferError::new(
                        ErrorCode::Internal,
                        format!(
                            "failed to serialize each item {index} for step '{}': {e}",
                            step.id
                        ),
                    )));
                }
            }
        }
        state
            .acc
            .set("each", serde_json::json!({ "item": item, "index": index }));

        let outcome = run_invocation(env, step, state, ResponseMode::Collect).await?;
        results.push(match outcome {
            InvocationOutcome::Responded => {
                serde_json::from_slice(&state.body).unwrap_or(serde_json::Value::Null)
            }
            InvocationOutcome::NoOutput => serde_json::Value::Null,
        });
    }
    state.acc.remove("each");

    let results = serde_json::Value::Array(results);
    state.body = match serde_json::to_vec(&results) {
        Ok(bytes) => Arc::new(bytes),
        Err(e) => {
            return Err(ShortCircuit::Error(WaferError::new(
                ErrorCode::Internal,
                format!("failed to serialize results of step '{}': {e}", step.id),
            )));
        }
    };
    // The array is a body, whatever an item's response, or an earlier
    // step's, said of its own.
    response_meta::forget_body(&mut state.msg.meta, true);
    state.acc.set(&step.id, results);
    Ok(())
}

/// Run all parallel branches of a step concurrently, each against a snapshot
/// of the current state, then merge the entries the branches wrote back into
/// the shared accumulator. All branches are awaited; on failure the first
/// failing branch in declaration order determines the step's outcome.
///
/// PERF-03: forking a branch no longer deep-copies the accumulator — the
/// pre-fork accumulator is frozen behind an `Arc` and every branch layers a
/// copy-on-write delta over it ([`Accumulator::branch_from`]); the body
/// snapshot is an `Arc` clone. The join merges exactly the branch deltas,
/// still skipping keys that existed at fork time (only unvalidated flows can
/// produce such collisions, and the deep-copy implementation discarded them
/// too).
async fn run_parallel(
    env: &StepEnv<'_>,
    branches: &[CompiledBranch],
    state: &mut ExecState,
) -> Result<(), ShortCircuit> {
    // Freeze the pre-fork accumulator. `state.acc` is left empty while the
    // branches run; it is restored from `parent` before any return below.
    let parent = Arc::new(std::mem::take(&mut state.acc));

    let branch_runs = branches.iter().map(|branch| {
        let mut branch_state = ExecState {
            acc: Accumulator::branch_from(parent.clone()),
            body: state.body.clone(),
            msg: state.msg.clone(),
            responder_record: state.responder_record.clone(),
        };
        async move {
            run_branch_steps(env, &branch.steps, &mut branch_state)
                .await
                .map(|()| branch_state.acc)
        }
    });
    let outcomes = futures::future::join_all(branch_runs).await;

    // Extract each successful branch's delta (dropping its reference to
    // `parent`) and remember the first failure in declaration order.
    let mut deltas: Vec<HashMap<String, serde_json::Value>> = Vec::with_capacity(outcomes.len());
    let mut first_failure = None;
    for outcome in outcomes {
        match outcome {
            Ok(branch_acc) => deltas.push(branch_acc.into_data()),
            Err(failure) => {
                if first_failure.is_none() {
                    first_failure = Some(failure);
                }
            }
        }
    }

    // Only keys that did not exist at fork time merge back.
    for delta in &mut deltas {
        delta.retain(|key, _| parent.get(key).is_none());
    }

    // All branch accumulators are gone, so the executor is the sole holder
    // again; restore the pre-fork accumulator without copying.
    state.acc = Arc::try_unwrap(parent).unwrap_or_else(|arc| (*arc).clone());

    if let Some(failure) = first_failure {
        return Err(failure);
    }
    for delta in deltas {
        for (key, value) in delta {
            state.acc.set(&key, value);
        }
    }
    Ok(())
}

/// Run one branch's steps strictly in order. `next` routing is not
/// supported inside branches (jump targets are flow-global and branches join
/// unconditionally), so it is rejected explicitly rather than ignored.
async fn run_branch_steps(
    env: &StepEnv<'_>,
    steps: &[CompiledStep],
    state: &mut ExecState,
) -> Result<(), ShortCircuit> {
    for step in steps {
        if step.next.is_some() {
            return Err(ShortCircuit::Error(WaferError::new(
                ErrorCode::InvalidArgument,
                format!(
                    "step '{}': 'next' routing inside parallel branches is not supported — branch steps run strictly in order",
                    step.id
                ),
            )));
        }
        run_step(env, step, state, ResponseMode::Collect).await?;
    }
    Ok(())
}

/// Resolve the step's input template (if any), dispatch its block, and apply
/// the resulting terminal to `state`. `Err` carries a flow short-circuit
/// (block missing, unresolvable input, Error under `on_error = "stop"`,
/// Drop, Halt, or a malformed stream), or — under
/// [`ResponseMode::ForwardStream`] — the step's streamed response.
async fn run_invocation(
    env: &StepEnv<'_>,
    step: &CompiledStep,
    state: &mut ExecState,
    mode: ResponseMode,
) -> Result<InvocationOutcome, ShortCircuit> {
    check_cancel_deadline(env)?;

    // --- Resolve input (data pipeline mode; template compiled at seal) ---
    if let Some(template) = &step.input {
        match template.resolve(&state.acc) {
            Ok(val) => match serde_json::to_vec(&val) {
                Ok(data) => state.body = Arc::new(data),
                Err(e) => {
                    return Err(ShortCircuit::Error(WaferError::new(
                        ErrorCode::Internal,
                        format!("failed to serialize input for step '{}': {}", step.id, e),
                    )));
                }
            },
            Err(e) => {
                return Err(ShortCircuit::Error(WaferError::new(
                    ErrorCode::InvalidArgument,
                    format!("input resolution failed in step '{}': {}", step.id, e),
                )));
            }
        }
    }

    // --- Dispatch target (alias → block + slot, resolved at seal). The
    //     compiled target carries the *canonical* block identity, not the
    //     flow's step id: WRAP keys access decisions off `node_id` and the
    //     resource owner is `{org}/{block}`; passing `step.id` here would
    //     attribute all WRAP calls to the (arbitrary) step name and cause
    //     false denials. ---
    let Some(target) = &step.target else {
        return Err(ShortCircuit::Error(WaferError::new(
            ErrorCode::Unimplemented,
            format!(
                "block '{}' in step '{}' is not registered",
                step.block_label, step.id
            ),
        )));
    };

    // --- Build RuntimeContext with the step's seal-parsed config ---
    // SEC-04: build the step context through `make_block_context` so the
    // step block's declared `requires` allowlist is enforced on `call_block`,
    // identically to top-level dispatch. `make_context` alone would leave the
    // step unrestricted.
    let ctx = env.wafer.make_block_context(
        &env.flow.id,
        &target.name,
        step.config.clone(),
        env.chain.cancelled.clone(),
        env.chain.deadline,
    );

    // --- Execute block (lazy init + observability via the shared
    //     dispatch scaffold, panic recovery via run_block_with_recovery,
    //     stream collection — or, for a streamed terminal response, the
    //     read of its leading meta — inside the observed window). Init
    //     failure comes back as a typed error so the flow short-circuits via
    //     the standard error path. ---
    // The block gets a lazily-cloned view of the shared body: the buffer is
    // copied only if the block polls its input, and `state.body` keeps the
    // original for middleware (Continue) blocks — which don't produce a
    // response body — without an eager per-step clone.
    let shared_body = state.body.clone();
    let step_input =
        InputStream::from_stream(futures::stream::once(
            async move { Ok((*shared_body).clone()) },
        ));
    let scaffold_result = crate::runtime::runner::run_resolved(
        &env.wafer.hooks,
        crate::runtime::runner::DispatchObs {
            flow_id: &env.flow.id,
            node_path: &step.id,
            block_name: &step.block_label,
        },
        crate::runtime::runner::DispatchTarget {
            resolved: &target.name,
            slot: &target.slot,
        },
        crate::runtime::runner::DispatchInit {
            block: &target.registered,
            template: &ctx,
        },
        state.msg.clone(),
        step_input,
        |msg, input| async {
            let output = crate::runtime::run_block_with_recovery(
                target.registered.block.as_ref(),
                &ctx,
                msg,
                input,
            )
            .await;
            match mode {
                ResponseMode::Collect => StepOutput::Collected(output.collect_buffered().await),
                ResponseMode::ForwardStream => open_terminal_output(output).await,
            }
        },
    )
    .await;
    let buf = match scaffold_result {
        Ok(StepOutput::Collected(buf)) => buf,
        Ok(StepOutput::Streaming { meta, output }) => {
            return Err(forward_stream(step, state, meta, output))
        }
        Err(init_failure) => return Err(ShortCircuit::Error(init_failure)),
    };

    // --- Refuse response meta no transport can send, before any of it is
    //     laid over the flow message (see the module docs). A middleware's
    //     `Continue` is checked only for the entries it changed. ---
    let produced: Vec<&MetaEntry> = match &buf {
        Ok(response) => response.meta.iter().collect(),
        Err(TerminalNotResponse::Error(e)) => e.meta.iter().collect(),
        Err(TerminalNotResponse::Drop { meta }) => meta.iter().collect(),
        Err(TerminalNotResponse::Halt(halt)) => halt.meta.iter().collect(),
        Err(TerminalNotResponse::Continue(next)) => next
            .meta
            .iter()
            .filter(|e| !state.msg.meta.contains(e))
            .collect(),
        Err(TerminalNotResponse::Malformed) => Vec::new(),
    };
    if let Some(invalid) = response_meta::first_unsendable(produced) {
        return Err(unsendable_meta_error(step, &invalid));
    }

    // --- Process result ---
    match buf {
        Ok(response) => {
            let has_body = !response.body.is_empty();
            state.body = Arc::new(response.body);

            // Lay the response's meta over the message (see the module docs)
            // and record which headers and cookies it wrote over what.
            response_meta::apply_response(
                &mut state.responder_record,
                &mut state.msg.meta,
                response.meta,
                has_body,
            );
            Ok(InvocationOutcome::Responded)
        }
        Err(TerminalNotResponse::Error(e)) => match env.flow.on_error {
            OnError::Stop => Err(ShortCircuit::Error(e)),
            OnError::Continue => {
                // Clear the body and fall through to the next step.
                state.body = Arc::new(Vec::new());
                Ok(InvocationOutcome::NoOutput)
            }
        },
        Err(TerminalNotResponse::Drop { meta }) => {
            // Short-circuit: block requested drop
            Err(ShortCircuit::Drop(meta))
        }
        Err(TerminalNotResponse::Halt(buf)) => {
            // Short-circuit: block produced a response and requests halt.
            // The flow boundary forwards the buffered response as a Halt
            // terminal so the HTTP listener can serve it while preserving
            // the signal.
            Err(ShortCircuit::Halt(buf))
        }
        Err(TerminalNotResponse::Continue(next_msg)) => {
            // Middleware block — update the message. The body was never
            // taken out of `state`, so the next step sees the original
            // input with no restore copy.
            response_meta::after_continue(
                &mut state.responder_record,
                &state.msg.meta,
                &next_msg.meta,
            );
            state.msg = next_msg;
            Ok(InvocationOutcome::NoOutput)
        }
        Err(TerminalNotResponse::Malformed) => Err(ShortCircuit::Error(WaferError::new(
            ErrorCode::Internal,
            format!(
                "block '{}' in step '{}' produced malformed output stream",
                step.block_label, step.id
            ),
        ))),
    }
}

/// Read a terminal step's output up to its first body event: a streaming
/// declaration in its leading meta ([`declares_streaming`], the rule every
/// transport decides by) followed by a body chunk is forwarded; anything
/// else — no declaration, or a terminal before any body — is collected to
/// exactly what [`OutputStream::collect_buffered`] makes of it unread.
async fn open_terminal_output(mut output: OutputStream) -> StepOutput {
    let meta = output.take_leading_meta().await;
    if declares_streaming(&meta) && matches!(output.peek().await, Some(StreamEvent::Chunk(_))) {
        return StepOutput::Streaming { meta, output };
    }
    output.prepend(meta.into_iter().map(StreamEvent::Meta));
    StepOutput::Collected(output.collect_buffered().await)
}

/// End the flow with the terminal step's streamed response: its leading
/// `meta` is checked and laid over the flow message exactly as a collected
/// response's meta is, and the stream (positioned on its first chunk) is
/// the flow's response. Unsendable leading meta fails the flow closed
/// before any of it is applied, and dropping `output` cancels the producer.
fn forward_stream(
    step: &CompiledStep,
    state: &mut ExecState,
    meta: Vec<MetaEntry>,
    output: OutputStream,
) -> ShortCircuit {
    if let Some(invalid) = response_meta::first_unsendable(&meta) {
        return unsendable_meta_error(step, &invalid);
    }
    // The stream has begun, so it is a body. Its first chunk may be empty:
    // reading on to the first byte would hold the head back.
    response_meta::apply_response(&mut state.responder_record, &mut state.msg.meta, meta, true);
    ShortCircuit::Stream {
        output,
        step: format!("block '{}' in step '{}'", step.block_label, step.id),
    }
}

/// The flow error for a step whose output carries response meta no
/// transport can send (see the module docs).
fn unsendable_meta_error(step: &CompiledStep, invalid: &InvalidResponseMeta) -> ShortCircuit {
    ShortCircuit::Error(WaferError::new(
        ErrorCode::Internal,
        format!(
            "block '{}' in step '{}' produced unsendable response meta: {}",
            step.block_label, step.id, invalid
        ),
    ))
}
