//! Static file server block for wafer-run.
//!
//! Provides `wafer-run/web`, an HTTP-handler block that serves assets out of
//! a `wafer-run/storage` folder with sensible defaults for caching, clean
//! URLs, SPA fallback, and MIME-type detection. The block is registered into
//! the runtime at link time via [`wafer_block::register_static_block!`]; consumers
//! enable it by depending on this crate and supplying a `wafer-run/web`
//! block-config entry.

#![warn(missing_docs)]

use std::{path::Path, sync::OnceLock};

use percent_encoding::percent_decode_str;
use wafer_block::*;
use wafer_core::clients::storage as store;

/// Default values for the block's seven config keys.
///
/// Single source of truth: rendered into the [`ConfigVar`] declarations in
/// [`Block::info`], applied by [`WebConfig::from_block_config`] when a key
/// is unset, and used via [`WebConfig::default`] when `handle()` runs
/// before `lifecycle(Init)` resolved a config.
const DEFAULT_WEB_ROOT: &str = "public";
/// Default URL prefix (none stripped).
const DEFAULT_WEB_PREFIX: &str = "";
/// Default SPA mode (off — missing paths 404).
const DEFAULT_WEB_SPA: bool = false;
/// Default index file name.
const DEFAULT_WEB_INDEX: &str = "index.html";
/// Default Cache-Control max-age (seconds) for unhashed assets.
const DEFAULT_CACHE_MAX_AGE: u32 = 3600;
/// Default Cache-Control max-age (seconds) for content-hashed assets.
const DEFAULT_IMMUTABLE_MAX_AGE: u32 = 31_536_000;
/// Default cache mode (existing per-file-type policy).
const DEFAULT_CACHE_MODE: &str = "normal";

/// How `Cache-Control` is chosen for a served file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CacheMode {
    /// HTML revalidates, hashed assets are immutable, everything else
    /// gets `cache_max_age`.
    Normal,
    /// Every response is `no-cache`. For a site whose files change under
    /// the visitor's feet — a development sandbox, a local preview of an
    /// export — where an `/assets/` file cached for a year would hide the
    /// edit that was just made.
    NoCache,
}

/// HTTP-handler block that serves static files from `wafer-run/storage`
/// with caching, clean-URL resolution, and optional SPA fallback.
///
/// A file is looked up under the name its URL spells: each `/`-separated
/// segment of the path is percent-decoded once, so `/My%20Photo.png` serves
/// `My Photo.png`. The path is read in the one spelling every HTTP adapter
/// writes ([`http_codec::canonical_path`]); any other names no file.
///
/// A page answers at its clean address too: `about.html` at `/about`,
/// `docs/index.html` at `/docs`. An exact router entry covers one address,
/// so an entry that is to cover files names their folder with `/**`:
/// `/members/**` covers every address of every file in `members/`.
///
/// Configure via `add_block_config("wafer-run/web", json!({...}))`:
///   - `web_root`: storage folder, relative to this block's own
///     `wafer-run/web/` storage namespace (default: "public", i.e.
///     `wafer-run/web/public`)
///   - `web_prefix`: URL prefix, whole path segments starting with `/`; only
///     paths under it are served, with it stripped (default: "", all paths)
///   - `web_spa`: serve index.html for missing paths (default: false)
///   - `web_index`: index file name (default: "index.html")
///   - `cache_max_age`: Cache-Control max-age for static assets (default: 3600)
///   - `immutable_max_age`: max-age for hashed assets (default: 31536000)
///   - `cache_mode`: "normal" or "no-cache" — forces every response to
///     `no-cache`, for sites edited live (default: "normal")
pub struct WebBlock {
    config: OnceLock<WebConfig>,
}

impl Default for WebBlock {
    fn default() -> Self {
        Self::new()
    }
}

impl WebBlock {
    /// Construct a `WebBlock` with no resolved config; the runtime fills it
    /// in via the `Init` lifecycle event before the first request is served.
    pub fn new() -> Self {
        Self {
            config: OnceLock::new(),
        }
    }

    async fn serve_file(ctx: &dyn Context, msg: &Message, config: &WebConfig) -> OutputStream {
        // A client's request line may hold no path: `*`, or a host alone, which
        // leaves the path empty. That is not the path `/`, and not the host's
        // mistake, so nothing is logged.
        let path = msg.path();
        if matches!(path, "" | "*") {
            return err_not_found("Not found");
        }

        // Routes are compared with the text of the path, and this block reads
        // the same text: only the one spelling of a path names a file.
        if !path.starts_with('/') || http_codec::canonical_path(path) != path {
            // The path stays out of the log: it may hold a token.
            tracing::warn!(
                "wafer-run/web: `req.resource` does not start with `/` or is not in the one \
                 spelling of a path, so it names no file; the host or block that writes it has \
                 to pass the path through wafer_block::http_codec::canonical_path"
            );
            return err_not_found("Not found");
        }

        // The prefix is a whole number of path segments: `/docs` serves
        // `/docs` and `/docs/...`, and nothing else — not `/docsecret.txt`,
        // and not a path outside the prefix at all.
        let Some(rest) = strip_web_prefix(path, &config.prefix) else {
            return err_not_found("Not found");
        };

        // What follows it names the file; the prefix itself is the root of the
        // site. A path that names none is answered like a file that is not
        // there, and a dotfile's as not found in SPA mode too.
        let rest = if rest.is_empty() { "/" } else { &rest };
        let Some(names) = file_names(rest, &config.index_file) else {
            return if config.spa && !has_dotfile(rest) {
                serve_index_spa(ctx, config).await
            } else {
                err_not_found("Not found")
            };
        };
        let key = names[0].as_str();

        // The next name is tried only on `ErrorCode::NotFound`; any other
        // storage error (PermissionDenied, Internal, …) propagates immediately
        // so the caller sees the real failure instead of a synthetic 404.
        match try_serve_static(ctx, &config.folder, &names).await {
            Ok((data, info)) => {
                // The type storage recorded, unless it recorded none or the
                // unknown type: then the one table, by the key's extension.
                let content_type = if info.content_type.is_empty()
                    || info.content_type == wafer_core::mime::UNKNOWN
                {
                    wafer_core::mime::mime_for_ext(Path::new(key)).to_string()
                } else {
                    info.content_type
                };

                let cc = cache_control(key, &content_type, config);
                OutputStream::respond_with_meta(
                    data,
                    vec![
                        MetaEntry {
                            key: META_RESP_CONTENT_TYPE.to_string(),
                            value: content_type,
                        },
                        MetaEntry {
                            key: format!("{META_RESP_HEADER_PREFIX}Cache-Control"),
                            value: cc,
                        },
                    ],
                )
            }
            Err(e) if e.code == ErrorCode::NotFound && config.spa => {
                serve_index_spa(ctx, config).await
            }
            Err(e) => OutputStream::error(e),
        }
    }
}

#[derive(Clone)]
struct WebConfig {
    folder: String,
    prefix: String,
    spa: bool,
    index_file: String,
    cache_max_age: u32,
    immutable_max_age: u32,
    cache_mode: CacheMode,
}

impl Default for WebConfig {
    fn default() -> Self {
        Self {
            folder: DEFAULT_WEB_ROOT.to_string(),
            prefix: DEFAULT_WEB_PREFIX.to_string(),
            spa: DEFAULT_WEB_SPA,
            index_file: DEFAULT_WEB_INDEX.to_string(),
            cache_max_age: DEFAULT_CACHE_MAX_AGE,
            immutable_max_age: DEFAULT_IMMUTABLE_MAX_AGE,
            cache_mode: CacheMode::Normal,
        }
    }
}

impl WebConfig {
    fn from_block_config(config: &BlockConfig) -> Result<Self, WaferError> {
        Ok(Self {
            folder: config.str_or("web_root", DEFAULT_WEB_ROOT).to_string(),
            prefix: normalize_web_prefix(config.str("web_prefix"))?,
            spa: config.bool("web_spa").unwrap_or(DEFAULT_WEB_SPA),
            index_file: index_name(config.str("web_index")).to_string(),
            cache_max_age: config
                .str("cache_max_age")
                .parse()
                .unwrap_or(DEFAULT_CACHE_MAX_AGE),
            immutable_max_age: config
                .str("immutable_max_age")
                .parse()
                .unwrap_or(DEFAULT_IMMUTABLE_MAX_AGE),
            cache_mode: match config.str_or("cache_mode", DEFAULT_CACHE_MODE) {
                "no-cache" => CacheMode::NoCache,
                _ => CacheMode::Normal,
            },
        })
    }
}

/// Strip the segment-bounded `prefix` from `path`: `Some(rest)` when `path`
/// is the prefix itself or continues it at a `/`, `None` otherwise. An empty
/// prefix is the whole site.
fn strip_web_prefix(path: &str, prefix: &str) -> Option<String> {
    match path.strip_prefix(prefix) {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => Some(rest.to_string()),
        _ => None,
    }
}

/// Normalise the `web_prefix` config: empty (or `/`) is no prefix, anything
/// else must start with `/`, is put into the one spelling request paths have
/// ([`http_codec::canonical_path`]) and loses a trailing `/`, so it is
/// compared as whole segments by [`strip_web_prefix`].
fn normalize_web_prefix(prefix: &str) -> Result<String, WaferError> {
    if prefix.is_empty() {
        return Ok(String::new());
    }
    if !prefix.starts_with('/') {
        return Err(WaferError {
            code: ErrorCode::InvalidArgument,
            message: format!("wafer-run/web: `web_prefix` must start with `/`, got {prefix:?}"),
            meta: vec![],
        });
    }
    Ok(http_codec::canonical_path(prefix)
        .trim_end_matches('/')
        .to_string())
}

/// The name of the index file as a storage key: without a slash at either end,
/// and [`DEFAULT_WEB_INDEX`] when nothing is left.
fn index_name(index_file: &str) -> &str {
    match index_file.trim_matches('/') {
        "" => DEFAULT_WEB_INDEX,
        name => name,
    }
}

/// The files `path`, a request path in its one spelling
/// ([`http_codec::canonical_path`]), can mean, in the order they are looked
/// for; `None` when it names no file.
///
/// The names are paths in the site's folder, without a slash at either end.
/// The root `/` means `index_file`. A name without an extension is a file, a
/// page or a folder: `/about` means `about`, `about.html` and
/// `about/<index_file>`.
///
/// `index_file` is read like the block's `web_index`: slashes at its ends are
/// dropped, and an empty one is `index.html`.
///
/// No file is named by a path in another spelling, by one with a segment that
/// is no file name (bytes that are not UTF-8, or a `/`, a `\` or a control
/// character in it), or by the path of a dotfile, `.well-known` excepted. That
/// holds for the root too: where the name of `index_file`, or of a folder in
/// it, begins with a dot, `/` names no file.
///
/// The empty path names nothing. A caller that takes a prefix of its own off
/// the path passes `/` when nothing is left.
pub fn file_names(path: &str, index_file: &str) -> Option<Vec<String>> {
    let index_file = index_name(index_file);
    if !path.starts_with('/') || http_codec::canonical_path(path) != path {
        return None;
    }
    let name = decode_path(path)?;

    // Storage key: the name without the slash it starts with and the one
    // it may end in. The root has no name left: it means the index file.
    let key = match name.trim_matches('/') {
        "" => index_file,
        key => key,
    };
    if has_dotfile(key) {
        return None;
    }

    let mut names = vec![key.to_string()];
    // Only a clean URL (no extension) can mean a page or a folder.
    if Path::new(key).extension().is_none() {
        names.push(format!("{key}.html"));
        names.push(format!("{key}/{index_file}"));
    }
    Some(names)
}

/// The file path that `path`, part of a request path, spells: each
/// `/`-separated segment percent-decoded once.
///
/// `None` when a segment is not a name this block looks up: bytes that are
/// not UTF-8, or a name holding a `/`, a `\` or a control character.
fn decode_path(path: &str) -> Option<String> {
    let mut names = Vec::new();
    for segment in path.split('/') {
        let name = percent_decode_str(segment).decode_utf8().ok()?;
        if name.contains(['/', '\\']) || name.contains(char::is_control) {
            return None;
        }
        names.push(name);
    }
    Some(names.join("/"))
}

/// Whether a segment of `path` is a dotfile's name, `.well-known` (ACME,
/// OAuth, etc.) excepted.
fn has_dotfile(path: &str) -> bool {
    path.split('/')
        .any(|seg| seg.starts_with('.') && seg.len() > 1 && seg != ".well-known")
}

fn is_hashed_asset(key: &str) -> bool {
    // Known hashed-asset directories
    let hashed_dirs = ["/assets/", "/_next/static/", "/static/js/", "/static/css/"];
    for dir in &hashed_dirs {
        if key.contains(dir) {
            return true;
        }
    }

    // Check filename for hash pattern: name.hash.ext or name-hash.ext
    let path = Path::new(key);
    if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
        for part in stem.split(&['.', '-'][..]) {
            if part.len() >= 6
                && part.len() <= 32
                && part.chars().all(|c| c.is_ascii_alphanumeric())
                && part.chars().any(|c| c.is_ascii_digit())
                && part.chars().any(|c| c.is_ascii_alphabetic())
            {
                return true;
            }
        }
    }

    false
}

fn cache_control(key: &str, content_type: &str, config: &WebConfig) -> String {
    if config.cache_mode == CacheMode::NoCache {
        return "no-cache".to_string();
    }

    // HTML: always revalidate
    if content_type.starts_with("text/html") {
        return "no-cache".to_string();
    }

    // Hashed assets: immutable
    if is_hashed_asset(key) {
        return format!("public, max-age={}, immutable", config.immutable_max_age);
    }

    // Everything else: standard cache
    format!("public, max-age={}", config.cache_max_age)
}

fn err_missing(key: &str) -> WaferError {
    WaferError {
        code: ErrorCode::NotFound,
        message: format!("static asset not found: {key}"),
        meta: vec![],
    }
}

/// Fetches the first of `names` that is there from `folder`, going on to the
/// next only when the previous attempt returned `ErrorCode::NotFound`. Any
/// other error code propagates immediately, so callers can distinguish "file
/// genuinely missing" from "storage refused / errored".
async fn try_serve_static(
    ctx: &dyn Context,
    folder: &str,
    names: &[String],
) -> Result<(Vec<u8>, store::ObjectInfo), WaferError> {
    let mut missing = err_missing(&names[0]);
    for (tried, name) in names.iter().enumerate() {
        match store::get(ctx, folder, name).await {
            // Whatever the last of several names returns is final.
            Err(e) if e.code == ErrorCode::NotFound && tried > 0 => missing = e,
            Err(e) if e.code == ErrorCode::NotFound => {}
            answer => return answer,
        }
    }
    Err(missing)
}

async fn serve_index_spa(ctx: &dyn Context, config: &WebConfig) -> OutputStream {
    match store::get(ctx, &config.folder, &config.index_file).await {
        Ok((data, _)) => OutputStream::respond_with_meta(
            data,
            vec![
                MetaEntry {
                    key: META_RESP_CONTENT_TYPE.to_string(),
                    value: "text/html; charset=utf-8".to_string(),
                },
                MetaEntry {
                    key: format!("{META_RESP_HEADER_PREFIX}Cache-Control"),
                    value: "no-cache".to_string(),
                },
            ],
        ),
        Err(_) => OutputStream::error(WaferError {
            code: ErrorCode::NotFound,
            message: "Index file not found".to_string(),
            meta: vec![],
        }),
    }
}

#[wafer_async_trait]
impl Block for WebBlock {
    fn info(&self) -> BlockInfo {
        BlockInfo::new(
            "wafer-run/web",
            "0.0.1",
            "http-handler@v1",
            "Static file server with caching and SPA support",
        )
        .infrastructure()
        .requires(vec!["wafer-run/storage".into()])
        .flow_config(vec![
            ConfigVar::new(
                "web_root",
                "Storage folder under which static files are served.",
                DEFAULT_WEB_ROOT,
            )
            .name("Web root"),
            ConfigVar::new(
                "web_prefix",
                "Optional URL path prefix (starting with `/`) that must \
                 precede every served file as whole path segments; it is \
                 stripped before the storage lookup and any other path is 404.",
                DEFAULT_WEB_PREFIX,
            )
            .name("URL prefix"),
            ConfigVar::new(
                "web_spa",
                "When true, requests for non-existent files fall back to \
                 the index file instead of 404 (single-page-app mode).",
                &DEFAULT_WEB_SPA.to_string(),
            )
            .name("SPA mode"),
            ConfigVar::new(
                "web_index",
                "File served at the prefix root and as the SPA fallback.",
                DEFAULT_WEB_INDEX,
            )
            .name("Index file"),
            ConfigVar::new(
                "cache_max_age",
                "Cache-Control max-age (seconds) for unhashed assets.",
                &DEFAULT_CACHE_MAX_AGE.to_string(),
            )
            .name("Cache max age"),
            ConfigVar::new(
                "immutable_max_age",
                "Cache-Control max-age (seconds) for content-hashed assets, \
                 which also receive the `immutable` directive.",
                &DEFAULT_IMMUTABLE_MAX_AGE.to_string(),
            )
            .name("Immutable max age"),
            ConfigVar::new(
                "cache_mode",
                "`normal` (HTML revalidates, hashed assets immutable) or `no-cache` \
                 (every file revalidates — for sites edited live).",
                DEFAULT_CACHE_MODE,
            )
            .name("Cache mode"),
        ])
    }

    async fn handle(&self, ctx: &dyn Context, msg: Message, _input: InputStream) -> OutputStream {
        // Only handle GET requests
        let action = msg.action().to_string();
        if !action.is_empty() && action != "retrieve" {
            return OutputStream::error(WaferError {
                code: ErrorCode::Unimplemented,
                message: "Only retrieve action is supported".to_string(),
                meta: vec![],
            });
        }

        let config = self.config.get().cloned().unwrap_or_default();

        Self::serve_file(ctx, &msg, &config).await
    }

    async fn lifecycle(
        &self,
        _ctx: &dyn Context,
        event: LifecycleEvent,
    ) -> std::result::Result<(), WaferError> {
        if matches!(event.event_type, LifecycleType::Init) {
            let block_config = BlockConfig::from_event(&event);
            let config = WebConfig::from_block_config(&block_config)?;
            tracing::info!(
                folder = %config.folder,
                spa = config.spa,
                "wafer-run/web configured"
            );
            self.config.set(config).ok();
        }
        Ok(())
    }
}

wafer_block::register_static_block!("wafer-run/web", WebBlock);

#[cfg(test)]
mod tests {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    };

    use chrono::Utc;
    use wafer_block::{codec, wire::storage::GetRequest};

    use super::*;

    /// Mock Context that returns scripted storage::get results.
    /// `responses` is consumed front-to-back per call_block invocation.
    /// Each entry is either `Ok(())` (respond with a two-frame ObjectInfo +
    /// body shape) or `Err(WaferError)` (respond with an error terminal).
    #[derive(Clone)]
    struct ScriptedStorageCtx {
        responses: Arc<Mutex<Vec<Result<(), WaferError>>>>,
        calls: Arc<Mutex<Vec<String>>>,
    }

    impl ScriptedStorageCtx {
        fn new(responses: Vec<Result<(), WaferError>>) -> Self {
            Self {
                responses: Arc::new(Mutex::new(responses)),
                calls: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[wafer_async_trait]
    impl Context for ScriptedStorageCtx {
        async fn call_block(
            &self,
            _block_name: &str,
            _msg: Message,
            input: InputStream,
        ) -> OutputStream {
            // Decode the storage GetRequest payload (lives on the InputStream,
            // per `call_service_streaming`) to capture the key asked for.
            let body = match input.collect_to_bytes().await {
                Ok(bytes) => bytes,
                Err(e) => return OutputStream::error(e),
            };
            if let Ok(req) = codec::decode::<GetRequest>(&body) {
                self.calls.lock().unwrap().push(req.key);
            }
            let next = self.responses.lock().unwrap().remove(0);
            match next {
                Ok(()) => {
                    // Two-frame response: ObjectInfo header chunk + body chunk
                    // + Complete. `store::get` consumes this via
                    // `buffered_header_and_body`.
                    let info = store::ObjectInfo {
                        key: String::new(),
                        size: 13,
                        content_type: "text/plain".to_string(),
                        last_modified: Utc::now(),
                    };
                    let header_bytes = codec::encode(&info).expect("encode ObjectInfo");
                    OutputStream::from_producer(move |sink, _cancel| async move {
                        sink.send_chunk(header_bytes).await.ok();
                        sink.send_chunk(b"file contents".to_vec()).await.ok();
                        let _ = sink.complete(vec![]).await;
                    })
                }
                Err(e) => OutputStream::error(e),
            }
        }

        fn is_cancelled(&self) -> bool {
            false
        }

        fn config_get(&self, _key: &str) -> Option<&str> {
            None
        }

        fn clone_arc(&self) -> Arc<dyn Context> {
            Arc::new(self.clone())
        }
        // Denies every access, as the trait's default `check_resource_access` does.
        fn resource_access_admitted(
            &self,
            _resource: &str,
            _resource_type: wafer_block::types::ResourceType,
            _access: wafer_block::types::ResourceAccess,
        ) -> bool {
            false
        }
    }

    fn err(code: ErrorCode, msg: &str) -> WaferError {
        WaferError {
            code,
            message: msg.to_string(),
            meta: vec![],
        }
    }

    #[test]
    fn declared_config_defaults_match_web_config_default() {
        let info = WebBlock::new().info();
        let default_of = |key: &str| {
            info.flow_config
                .iter()
                .find(|v| v.key == key)
                .map(|v| v.default.clone())
                .expect("ConfigVar must be declared")
        };
        let cfg = WebConfig::default();
        assert_eq!(default_of("web_root"), cfg.folder);
        assert_eq!(default_of("web_prefix"), cfg.prefix);
        assert_eq!(default_of("web_spa"), cfg.spa.to_string());
        assert_eq!(default_of("web_index"), cfg.index_file);
        assert_eq!(default_of("cache_max_age"), cfg.cache_max_age.to_string());
        assert_eq!(
            default_of("immutable_max_age"),
            cfg.immutable_max_age.to_string(),
        );
    }

    fn names(path: &str) -> Vec<String> {
        file_names(path, DEFAULT_WEB_INDEX).expect("the path names a file")
    }

    #[tokio::test]
    async fn try_serve_static_propagates_permission_denied_on_bare_key() {
        let ctx =
            ScriptedStorageCtx::new(vec![Err(err(ErrorCode::PermissionDenied, "WRAP denied"))]);
        let result = try_serve_static(&ctx, "public", &names("/page")).await;
        let e = result.expect_err("must propagate PermissionDenied");
        assert_eq!(e.code, ErrorCode::PermissionDenied);
        assert_eq!(ctx.calls(), vec!["page".to_string()]);
    }

    #[tokio::test]
    async fn try_serve_static_retries_on_not_found_extensionless_key() {
        let ctx = ScriptedStorageCtx::new(vec![
            Err(err(ErrorCode::NotFound, "missing")),
            Err(err(ErrorCode::NotFound, "missing")),
            Ok(()),
        ]);
        let result = try_serve_static(&ctx, "public", &names("/page")).await;
        assert!(result.is_ok(), "third attempt should succeed");
        assert_eq!(
            ctx.calls(),
            vec![
                "page".to_string(),
                "page.html".to_string(),
                "page/index.html".to_string()
            ],
        );
    }

    #[tokio::test]
    async fn try_serve_static_does_not_retry_for_keys_with_extension() {
        let ctx = ScriptedStorageCtx::new(vec![Err(err(ErrorCode::NotFound, "missing"))]);
        let result = try_serve_static(&ctx, "public", &names("/app.js")).await;
        let e = result.expect_err("must propagate NotFound without retry");
        assert_eq!(e.code, ErrorCode::NotFound);
        assert_eq!(ctx.calls(), vec!["app.js".to_string()]);
    }

    #[tokio::test]
    async fn try_serve_static_propagates_internal_error_mid_chain() {
        let ctx = ScriptedStorageCtx::new(vec![
            Err(err(ErrorCode::NotFound, "missing")),
            Err(err(ErrorCode::Internal, "disk read fail")),
        ]);
        let result = try_serve_static(&ctx, "public", &names("/page")).await;
        let e = result.expect_err("Internal must propagate");
        assert_eq!(e.code, ErrorCode::Internal);
        assert_eq!(
            ctx.calls(),
            vec!["page".to_string(), "page.html".to_string()],
        );
    }

    /// Integration-level guard on the outer match in `WebBlock::handle()`:
    /// with SPA mode enabled, a non-`NotFound` storage error (here
    /// `PermissionDenied`) must propagate as the real error and must NOT
    /// trigger the `serve_index_spa` fallthrough (which would mask it as a
    /// `NotFound` 404). Only `ErrorCode::NotFound && config.spa` may fall
    /// through to the SPA index.
    #[tokio::test]
    async fn handle_falls_through_to_spa_only_on_not_found() {
        // Configure the block with SPA mode enabled via a synthetic Init
        // lifecycle event carrying `web_spa: "true"`.
        let block = WebBlock::new();
        // Inline JSON so we don't need a `serde_json` dev-dep for one literal.
        let init_data = br#"{"web_spa":"true"}"#.to_vec();
        block
            .lifecycle(
                &ScriptedStorageCtx::new(vec![]),
                LifecycleEvent {
                    event_type: LifecycleType::Init,
                    data: init_data,
                },
            )
            .await
            .expect("Init lifecycle should succeed");

        // Storage returns PermissionDenied on the very first lookup. The
        // helper must propagate without retry, and the outer match must NOT
        // fall through to `serve_index_spa` despite `config.spa == true`.
        let ctx =
            ScriptedStorageCtx::new(vec![Err(err(ErrorCode::PermissionDenied, "WRAP denied"))]);
        let mut msg = Message::new("retrieve");
        msg.set_meta(crate::meta::META_REQ_RESOURCE, "/private/page");
        msg.set_meta(crate::meta::META_REQ_ACTION, "retrieve");

        let out = block.handle(&ctx, msg, InputStream::empty()).await;
        let terminal = out
            .collect_buffered()
            .await
            .expect_err("PermissionDenied must surface as an error terminal");
        let propagated: WaferError = terminal.into();
        assert_eq!(
            propagated.code,
            ErrorCode::PermissionDenied,
            "outer match must propagate the real storage error, not synthesize a NotFound via SPA fallthrough",
        );
        // Only one storage round-trip — the helper did not retry on
        // non-`NotFound`, and the SPA fallthrough did not fire a second one.
        assert_eq!(ctx.calls(), vec!["private/page".to_string()]);
    }

    /// `/` strips to an EMPTY storage key. The storage handler rejects an
    /// empty path component with `InvalidArgument` (not `NotFound`), which
    /// never reaches the `NotFound && config.spa` fallthrough. So `/` goes
    /// straight to `config.index_file`, without even going through the storage
    /// layer's own NotFound-driven fallback.
    #[tokio::test]
    async fn handle_serves_index_for_the_root_with_spa() {
        let block = WebBlock::new();
        let init_data = br#"{"web_spa":"true"}"#.to_vec();
        block
            .lifecycle(
                &ScriptedStorageCtx::new(vec![]),
                LifecycleEvent {
                    event_type: LifecycleType::Init,
                    data: init_data,
                },
            )
            .await
            .expect("Init lifecycle should succeed");

        // A single scripted success — if the key resolved straight to
        // `index.html` (which has an extension, so `try_serve_static` never
        // retries) this is the only storage round-trip needed.
        let ctx = ScriptedStorageCtx::new(vec![Ok(())]);
        let mut msg = Message::new("retrieve");
        msg.set_meta(crate::meta::META_REQ_RESOURCE, "/");
        msg.set_meta(crate::meta::META_REQ_ACTION, "retrieve");

        let out = block.handle(&ctx, msg, InputStream::empty()).await;
        let response = out
            .collect_buffered()
            .await
            .expect("the root must serve the index, not error");
        assert_eq!(response.body, b"file contents");
        assert_eq!(ctx.calls(), vec!["index.html".to_string()]);
    }

    // NOTE: today's `is_hashed_asset` heuristic matches a hashed-asset
    // directory only when the key has a `/` immediately before it, so a
    // top-level `assets/…` key is NOT treated as hashed (only a nested one
    // like `en/assets/…` is). That is existing, unchanged behavior — do not
    // "fix" it here.
    #[test]
    fn cache_control_default_mode_keeps_existing_policy() {
        let cfg = WebConfig::default();
        assert_eq!(
            cache_control("index.html", "text/html; charset=utf-8", &cfg),
            "no-cache"
        );
        assert_eq!(
            cache_control("en/assets/app.js", "application/javascript", &cfg),
            "public, max-age=31536000, immutable"
        );
        assert_eq!(
            cache_control("style.css", "text/css", &cfg),
            "public, max-age=3600"
        );
    }

    #[test]
    fn cache_control_no_cache_mode_revalidates_everything() {
        let cfg = WebConfig {
            cache_mode: CacheMode::NoCache,
            ..WebConfig::default()
        };
        assert_eq!(
            cache_control("index.html", "text/html; charset=utf-8", &cfg),
            "no-cache"
        );
        assert_eq!(
            cache_control("en/assets/app.js", "application/javascript", &cfg),
            "no-cache"
        );
        assert_eq!(cache_control("style.css", "text/css", &cfg), "no-cache");
    }

    #[test]
    fn cache_mode_parses_from_block_config() {
        let event = LifecycleEvent {
            event_type: LifecycleType::Init,
            data: br#"{"cache_mode":"no-cache"}"#.to_vec(),
        };
        let cfg =
            WebConfig::from_block_config(&BlockConfig::from_event(&event)).expect("valid config");
        assert_eq!(cfg.cache_mode, CacheMode::NoCache);

        let event = LifecycleEvent {
            event_type: LifecycleType::Init,
            data: br#"{"cache_mode":"sometimes"}"#.to_vec(),
        };
        let cfg =
            WebConfig::from_block_config(&BlockConfig::from_event(&event)).expect("valid config");
        assert_eq!(
            cfg.cache_mode,
            CacheMode::Normal,
            "unknown values fall back to the default"
        );
    }

    async fn init_with(data: &[u8]) -> WebBlock {
        let block = WebBlock::new();
        block
            .lifecycle(
                &ScriptedStorageCtx::new(vec![]),
                LifecycleEvent {
                    event_type: LifecycleType::Init,
                    data: data.to_vec(),
                },
            )
            .await
            .expect("Init lifecycle should succeed");
        block
    }

    async fn get(
        block: &WebBlock,
        path: &str,
        ctx: &ScriptedStorageCtx,
    ) -> Result<Vec<u8>, WaferError> {
        let mut msg = Message::new("retrieve");
        msg.set_meta(crate::meta::META_REQ_RESOURCE, path);
        msg.set_meta(crate::meta::META_REQ_ACTION, "retrieve");
        block
            .handle(ctx, msg, InputStream::empty())
            .await
            .collect_buffered()
            .await
            .map(|r| r.body)
            .map_err(Into::into)
    }

    /// A prefix is whole segments: `/docs` must not serve `/docsecret.txt`
    /// (as `ecret.txt`), and a path outside the prefix must not be served
    /// from the root of the folder either.
    #[tokio::test]
    async fn web_prefix_is_enforced_and_segment_bounded() {
        let block = init_with(br#"{"web_prefix":"/docs/"}"#).await;
        for outside in ["/docsecret.txt", "/secret.txt", "/"] {
            let ctx = ScriptedStorageCtx::new(vec![Ok(())]);
            let e = get(&block, outside, &ctx)
                .await
                .expect_err("a path outside the prefix must not be served");
            assert_eq!(e.code, ErrorCode::NotFound, "{outside}");
            assert!(
                ctx.calls().is_empty(),
                "{outside} reached storage: {:?}",
                ctx.calls()
            );
        }

        let ctx = ScriptedStorageCtx::new(vec![Ok(())]);
        get(&block, "/docs/guide.txt", &ctx)
            .await
            .expect("inside the prefix");
        assert_eq!(ctx.calls(), vec!["guide.txt".to_string()]);

        let ctx = ScriptedStorageCtx::new(vec![Ok(())]);
        get(&block, "/docs", &ctx).await.expect("the prefix itself");
        assert_eq!(ctx.calls(), vec!["index.html".to_string()]);
    }

    #[tokio::test]
    async fn web_prefix_without_leading_slash_fails_init() {
        let e = WebBlock::new()
            .lifecycle(
                &ScriptedStorageCtx::new(vec![]),
                LifecycleEvent {
                    event_type: LifecycleType::Init,
                    data: br#"{"web_prefix":"docs"}"#.to_vec(),
                },
            )
            .await
            .expect_err("a relative prefix can never match a request path");
        assert_eq!(e.code, ErrorCode::InvalidArgument);
    }

    /// The slash a path starts with, and the one it may end in, are no part
    /// of the key, nor is one the configured index file starts with.
    #[tokio::test]
    async fn storage_is_asked_for_a_key_without_outer_slashes() {
        let block = init_with(br#"{"web_index":"/start.html"}"#).await;
        for (path, key) in [
            ("/", "start.html"),
            ("/docs", "docs"),
            ("/docs/", "docs"),
            ("/docs/a.txt", "docs/a.txt"),
        ] {
            let ctx = ScriptedStorageCtx::new(vec![Ok(())]);
            get(&block, path, &ctx).await.expect("the file is served");
            assert_eq!(ctx.calls(), vec![key.to_string()], "{path}");
        }
    }

    /// An index file with a name that begins with a dot, or in a folder with
    /// one, is what single-page mode shows, at the root as at every address
    /// that names no other file. Without that mode the root names no file.
    #[tokio::test]
    async fn single_page_mode_shows_an_index_file_with_a_dot_at_the_root() {
        for index in [".index.html", ".app/index.html"] {
            for (path, before) in [("/", vec![]), ("/a.txt", vec!["a.txt"])] {
                let block =
                    init_with(format!(r#"{{"web_spa":true,"web_index":"{index}"}}"#).as_bytes())
                        .await;
                let mut answers: Vec<_> = before
                    .iter()
                    .map(|_| Err(err(ErrorCode::NotFound, "missing")))
                    .collect();
                answers.push(Ok(()));
                let ctx = ScriptedStorageCtx::new(answers);
                get(&block, path, &ctx).await.expect("the index file");
                assert_eq!(ctx.calls(), [before, vec![index]].concat(), "{path}");
            }

            let block = init_with(format!(r#"{{"web_index":"{index}"}}"#).as_bytes()).await;
            let ctx = ScriptedStorageCtx::new(vec![Ok(())]);
            let refused = get(&block, "/", &ctx).await.expect_err("no file");
            assert_eq!(refused.code, ErrorCode::NotFound);
            assert!(ctx.calls().is_empty());
        }
    }

    /// A file is looked up under the name its URL spells: each segment is
    /// percent-decoded once, so `%2520` is the text `%20`.
    #[tokio::test]
    async fn a_percent_encoded_path_asks_storage_for_the_decoded_key() {
        let block = WebBlock::new();
        let cases = [
            ("/images/My%20Photo.png", "images/My Photo.png"),
            ("/caf%C3%A9.html", "café.html"),
            ("/a%23b%3F.txt", "a#b?.txt"),
            ("/100%25.html", "100%.html"),
            ("/a%2520b.txt", "a%20b.txt"),
            ("/a%2Ab.txt", "a*b.txt"),
        ];
        let mut asked = Vec::new();
        for (path, _) in cases {
            let ctx = ScriptedStorageCtx::new(vec![Ok(())]);
            get(&block, path, &ctx).await.expect("the file is served");
            asked.push((path, ctx.calls()));
        }
        assert_eq!(
            asked,
            cases.map(|(path, key)| (path, vec![key.to_string()]))
        );
    }

    /// A path that names no file (a separator or a control character inside a
    /// segment, bytes that are not UTF-8) is answered like a file that is not
    /// there: the index in SPA mode, else `NotFound`. A dotfile is `NotFound`
    /// in both.
    #[tokio::test]
    async fn a_path_that_names_no_file_is_answered_like_a_missing_file() {
        let no_file = ["/a%2Fb", "/a%5Cb", "/a%00b", "/a%0Ab", "/%FF"];
        let dotfile = ["/.git/config", "/.git%2Fconfig", "/.git/a%2Fb"];
        let not_found = (Err(ErrorCode::NotFound), vec![]);
        let index = (
            Ok(b"file contents".to_vec()),
            vec!["index.html".to_string()],
        );
        for (config, missing) in [("{}", &not_found), (r#"{"web_spa":true}"#, &index)] {
            let block = init_with(config.as_bytes()).await;
            let rows = no_file
                .map(|path| (path, missing))
                .into_iter()
                .chain(dotfile.map(|path| (path, &not_found)));
            for (path, expected) in rows {
                let ctx = ScriptedStorageCtx::new(vec![Ok(())]);
                let answer = get(&block, path, &ctx).await.map_err(|e| e.code);
                assert_eq!(&(answer, ctx.calls()), expected, "{config} {path}");
            }
        }
    }

    /// Counts the warnings logged on the thread it is the default of.
    struct CountWarnings(Arc<AtomicUsize>);

    impl tracing::Subscriber for CountWarnings {
        fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
            *metadata.level() == tracing::Level::WARN
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, _: &tracing::Event<'_>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }

    /// Only the one spelling of a path names a file. Another one, and a path
    /// that does not start with `/`, is `NotFound` without asking storage, in
    /// SPA mode too, and one warning tells its writer how to write it. An
    /// empty path and `*` get the same answer and no warning: a client's
    /// request line may hold no path.
    ///
    /// No other test may get that warning: `tracing` settles at a call site's
    /// first use whether anything listens there, and a test on another thread,
    /// where nothing does, could settle that before this one.
    #[tokio::test]
    async fn a_path_in_another_spelling_names_no_file() {
        let warnings = Arc::new(AtomicUsize::new(0));
        let _default = tracing::subscriber::set_default(CountWarnings(warnings.clone()));
        let refused = [
            ("", 0),
            ("*", 0),
            ("a.txt", 1),
            ("//a.txt", 1),
            ("/./a.txt", 1),
            ("/x/../a.txt", 1),
            ("/x/%2e%2e/a.txt", 1),
            ("/%61.txt", 1),
            ("/caf%c3%a9.txt", 1),
            ("/café.txt", 1),
            ("/a b.txt", 1),
            ("/a*b.txt", 1),
            ("/100%.txt", 1),
        ];
        for config in ["{}", r#"{"web_spa":true}"#] {
            let block = init_with(config.as_bytes()).await;
            for (path, warned) in refused {
                let ctx = ScriptedStorageCtx::new(vec![Ok(())]);
                let answer = get(&block, path, &ctx).await.map_err(|e| e.code);
                assert_eq!(
                    (answer, ctx.calls(), warnings.swap(0, Ordering::Relaxed)),
                    (Err(ErrorCode::NotFound), vec![], warned),
                    "{config} {path:?}"
                );
            }
            let ctx = ScriptedStorageCtx::new(vec![Ok(())]);
            get(&block, "/caf%C3%A9.txt", &ctx)
                .await
                .expect("the one spelling names the file");
            assert_eq!(ctx.calls(), vec!["café.txt".to_string()], "{config}");
            assert_eq!(warnings.load(Ordering::Relaxed), 0, "{config}");
        }
    }

    /// `web_prefix` is part of a request path, so it is compared in the one
    /// spelling request paths have, however the config writes it.
    #[tokio::test]
    async fn web_prefix_may_be_written_in_any_spelling() {
        for prefix in ["/my%20docs", "/my docs", "/%6Dy%20docs/", "//my%20docs//"] {
            let config = format!(r#"{{"web_prefix":"{prefix}"}}"#);
            let block = init_with(config.as_bytes()).await;
            let ctx = ScriptedStorageCtx::new(vec![Ok(())]);
            get(&block, "/my%20docs/a%20b.txt", &ctx)
                .await
                .unwrap_or_else(|e| panic!("{prefix}: {e:?}"));
            assert_eq!(ctx.calls(), vec!["a b.txt".to_string()], "{prefix}");
        }
    }
}
