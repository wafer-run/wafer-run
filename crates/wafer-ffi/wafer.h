/*
 * wafer.h — C header for the WAFER runtime FFI layer (crates/wafer-ffi).
 *
 * go/wafer-run-go/wafer.h is a byte-identical copy for cgo; scripts/check.sh
 * fails when the two differ or when a wafer_* symbol libwafer_ffi exports is
 * missing here.
 *
 * All complex data crosses the FFI boundary as JSON C strings.
 *
 * Operations split into two flavours:
 *
 *   Synchronous (return-value):
 *     wafer_new, wafer_free, wafer_register, wafer_register_block,
 *     wafer_flows_info, wafer_has_block, wafer_free_string
 *
 *     Strings returned by these must be freed via wafer_free_string().
 *     Functions that can fail return NULL on success, or a JSON error
 *     string on failure.
 *
 *   Asynchronous (callback-based):
 *     wafer_resolve, wafer_start, wafer_stop, wafer_run
 *
 *     These spawn work on the FFI's internal tokio runtime and return
 *     immediately. The supplied wafer_done_cb is invoked when the work
 *     completes, possibly from a tokio worker thread (on the caller's
 *     thread for a call that fails up front, and on the thread calling
 *     wafer_free for a call it cancels). The `result`
 *     pointer passed to the callback is owned by the FFI and freed
 *     after the callback returns — copy any data you need before
 *     returning. For lifecycle ops the callback's result is NULL on
 *     success; for wafer_run the callback's result is always non-NULL.
 *
 *     The callback is required. Each returns WAFER_ACCEPTED when it took
 *     the work, or WAFER_REFUSED_NULL_CALLBACK — having done nothing, and
 *     with nothing to call back — when `cb` is NULL. An accepted call
 *     invokes its callback exactly once: when the work succeeds or fails,
 *     with an error if it panics, and with a "Cancelled" error if
 *     wafer_free cancels it.
 */

#ifndef WAFER_H
#define WAFER_H

#include <stddef.h>

#ifdef __cplusplus
extern "C" {
#endif

/* Opaque handle to the WAFER runtime. */
typedef struct WaferRuntime WaferRuntime;

/*
 * Completion callback for async ops.
 *
 *   result    — for lifecycle ops: NULL on success, JSON error string on
 *               failure. For wafer_run: always non-NULL, JSON result string.
 *               Pointer is owned by the FFI; freed after the callback
 *               returns. Copy what you need before returning.
 *   user_data — opaque payload passed through unchanged from the call site.
 */
typedef void (*wafer_done_cb)(const char* result, void* user_data);

/* Returned by an async op that took the work: `cb` will be invoked. */
#define WAFER_ACCEPTED 0
/*
 * Returned by an async op whose `cb` is NULL. Nothing was done and nothing
 * will call back: every async op's completion is load-bearing (wafer_stop
 * must finish before wafer_free; wafer_run's result is its output), so there
 * is no fire-and-forget form.
 */
#define WAFER_REFUSED_NULL_CALLBACK (-1)

/* --- Lifecycle ----------------------------------------------------------- */

/* Create a new WAFER runtime instance. Returns NULL on allocation failure. */
WaferRuntime* wafer_new(void);

/*
 * Free a WAFER runtime instance. Passing NULL is a no-op.
 *
 * Every async call that has not called back yet is cancelled: its callback
 * fires with a "Cancelled" error before wafer_free returns, and its work is
 * dropped. Call wafer_stop and wait for its callback first to let accepted
 * wafer_run calls finish and block lifecycle(Stop) handlers run. Called
 * from within a tokio runtime (inside a wafer_done_cb, or from a Rust
 * embedder's async context), it shuts the FFI's runtime down in the
 * background: the cancelled callbacks have fired before it returns, but
 * callbacks already running on the FFI's threads may finish after.
 *
 * No other call may use `w` concurrently with or after this one.
 */
void wafer_free(WaferRuntime* w);

/*
 * Resolve all block references in registered flows (async). A runtime is
 * resolved once: a second call reports an error.
 *
 * Returns WAFER_ACCEPTED immediately and invokes `cb` with NULL on success,
 * or a JSON error string on failure.
 */
int wafer_resolve(WaferRuntime* w, wafer_done_cb cb, void* user_data);

/*
 * Start the runtime without spawning block listeners (async). Resolves the
 * runtime first unless wafer_resolve already did; after a failed
 * wafer_resolve it reports that failure again.
 *
 * Returns WAFER_ACCEPTED immediately and invokes `cb` with NULL on success,
 * or a JSON error string on failure.
 */
int wafer_start(WaferRuntime* w, wafer_done_cb cb, void* user_data);

/*
 * Stop the runtime and shut down all block instances (async).
 *
 * Returns WAFER_ACCEPTED immediately; from then on wafer_run is refused
 * (its callback reports "Unavailable"). Once every wafer_run accepted
 * before it has called back, the blocks' lifecycle(Stop) handlers run and
 * `cb` is invoked: NULL on success, a JSON error string if shutdown
 * panicked. A second wafer_stop waits for the first, reports the same
 * outcome, and does not stop the blocks again, even after a panic. Must be awaited before wafer_free so that block
 * lifecycle(Stop) handlers run.
 */
int wafer_stop(WaferRuntime* w, wafer_done_cb cb, void* user_data);

/* --- Registration -------------------------------------------------------- */

/*
 * Register a block or flow definition from a file path.
 * If path ends with .wasm, registers a WASM block with the given name, which
 * must be the name the block reports in its BlockInfo (a mismatch is refused).
 * Such a block runs with no capabilities, whatever it declares; register it
 * with wafer_register_block to grant it some.
 * Otherwise, reads the file as a JSON flow definition.
 * name: identifier (block type name for .wasm, ignored for flow defs)
 * path: filesystem path to the .wasm or .json file
 * Returns NULL on success, or a JSON error string on failure.
 * Caller must free the returned string with wafer_free_string().
 * Call it from your own thread, never from inside a wafer_done_cb.
 */
char* wafer_register(WaferRuntime* w, const char* name, const char* path);

/*
 * Register the WASM block at `path` under `name` (the name the block reports
 * in its BlockInfo), bounded by `capabilities_json`: a JSON BlockCapabilities
 * object, e.g.
 *   {"collections": {"Only": ["acme__widget__items"]}, "crypto": true}
 * An allowlist field is "None", "Any" or {"Only": [...]}; a flag is a bool.
 * The block runs under that bound intersected with what it declares. A field
 * the object omits denies, so {} grants nothing.
 * Returns NULL on success, or a JSON error string on failure (including an
 * invalid capabilities_json). Caller must free the returned string with
 * wafer_free_string(). Call it from your own thread, never from inside a
 * wafer_done_cb.
 */
char* wafer_register_block(WaferRuntime* w,
                           const char* name,
                           const char* path,
                           const char* capabilities_json);

/* --- Execution ----------------------------------------------------------- */

/*
 * Run a flow with the given message (async). The message carries no body;
 * wafer_run dispatches with an empty input stream.
 *
 *   flow_id      — the flow identifier
 *   message_json — JSON string matching the Message schema:
 *                  {"kind": "...", "meta": [{"key": "...", "value": "..."}]}
 *                  Both fields are required; `meta` may be [].
 *
 * A request path goes into the meta entry "req.resource", in its one
 * spelling:
 *   - it starts with "/" and has no empty, "." or ".." segment; a "/" at its
 *     end stays;
 *   - in a segment, ASCII letters, digits and -._~!$&'()+,;=:@ are written
 *     as they are, and every other byte as an escape with capital hex
 *     digits: "/@me" and "/caf%C3%A9", not "/%40me" and "/caf%c3%a9".
 * A host that holds the path already escaped decodes each segment once before
 * it applies these rules: otherwise "%20" becomes "%2520", which is valid and
 * names another file.
 * Routes are compared with that text. Another spelling is not converted: it
 * can miss the route written for the path, and "wafer-run/web" serves no
 * file for it.
 *
 * Returns WAFER_ACCEPTED immediately and, once the flow has finished and its
 * response body is collected, invokes `cb` with a JSON result string of the
 * form
 *   {"action": "respond|drop|error|continue|halt", ...}
 * After wafer_stop the flow does not run: the result is an "Unavailable"
 * error.
 *
 * Every action carries a "meta" object of string values holding ONLY
 * response entries, for the host to apply to its response:
 *   "resp.status"         the status code, e.g. "404"
 *   "resp.content_type"   the Content-Type
 *   "resp.header.{name}"  one header, {name} as the block wrote it (compare
 *                         case-insensitively; any case of "set-cookie" is
 *                         one Set-Cookie directive)
 *   "resp.set_cookie.{id}" one Set-Cookie directive: the value is the whole
 *                         directive ("sid=abc; Path=/; HttpOnly"), emitted as
 *                         its own Set-Cookie header, never joined. {id} only
 *                         keeps two cookies' keys apart (a block's cookie
 *                         helpers write "{name}[;Domain={d}][;Path={p}]",
 *                         e.g. "resp.set_cookie.sid;Path=/api"); read
 *                         nothing from it.
 * Request state (headers, cookies, caller identity, client IP, query) never
 * crosses this boundary, even when the block built its terminal from the
 * request message.
 * "respond" carries "body" (UTF-8) or "body_base64" (other bytes), "halt"
 * always "body_base64", "error" an {"code","message","detail_code"?}
 * object, "continue" the follow-up message's "kind". "drop" is a bodiless
 * 204: its meta holds only headers and cookies.
 *
 * A response with status 204, 205 or 304 has no body. A "respond" or "halt"
 * with one of them carries an empty body and no "resp.content_type". Send an
 * "error" with one of them the same way: no body, no Content-Type. Where the
 * platform tells an empty body from none, as Fetch's Response does, pass
 * none.
 *
 * The result pointer is freed by the FFI after the callback returns.
 */
int wafer_run(WaferRuntime* w,
              const char* flow_id,
              const char* message_json,
              wafer_done_cb cb,
              void* user_data);

/* --- Introspection ------------------------------------------------------- */

/*
 * Get info about all registered flows.
 * Returns a JSON array of FlowInfo objects, or a JSON {"error": ...} object
 * if the call panicked. Caller must free the returned string with
 * wafer_free_string(). Call it from your own thread, never from inside a
 * wafer_done_cb.
 */
char* wafer_flows_info(WaferRuntime* w);

/*
 * Check whether a block type is registered.
 * Returns 1 if registered, 0 if not, -1 if the call panicked. Call it from
 * your own thread, never from inside a wafer_done_cb.
 */
int wafer_has_block(WaferRuntime* w, const char* type_name);

/* --- Memory -------------------------------------------------------------- */

/*
 * Free a string previously returned by a synchronous wafer_* function.
 * Async callbacks receive FFI-owned strings that are freed automatically
 * when the callback returns; do not pass those pointers to this function.
 */
void wafer_free_string(char* s);

#ifdef __cplusplus
}
#endif

#endif /* WAFER_H */
