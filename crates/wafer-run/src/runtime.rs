use std::{
    collections::HashMap,
    sync::{atomic::AtomicBool, Arc},
};

use wafer_block::{core_types::*, error::RuntimeError, Block};

use crate::{context::RuntimeContext, observability::ObservabilityBus, platform::Instant};

/// The gates a `call_block` passes before its callee runs — one
/// implementation, shared by `RuntimeContext` and any embedder `Context`.
pub mod call_gates;
/// Config-expansion passes run during `seal()` (composite configs,
/// declarative flow configs, `uses` contributions).
pub(crate) mod config_expand;
pub mod config_source;
/// Seal-time compiled dispatch data: parsed block configs, interface specs,
/// compiled flows (PERF-03).
pub(crate) mod exec_plan;
/// Runtime-wide wait-for graph of in-flight inits, used to refuse the wait
/// that would close a cycle when blocks' `Init`s call each other.
pub(crate) mod init_waits;
/// Lifecycle orchestrator: drives `setup` → `validate_config` → `start` across all blocks.
pub mod lifecycle;
/// Block-registration core (registry maps + WRAP state), grouped out of `Wafer`.
pub(crate) mod registration;
/// Block registry — name-to-instance map populated via `Wafer::register_block`.
pub mod registry;
/// Seal-time download of lockfile-pinned blocks whose cache is missing
/// (wasm feature).
#[cfg(feature = "wasm")]
pub(crate) mod remote;
/// Per-block runner with cancellation, timeout and observability hook wiring.
pub mod runner;
/// `seal()` — the once-per-boot finalization pipeline.
pub(crate) mod seal;
pub mod slot;
/// Post-registration validation of declared interfaces and block configs.
pub mod validation;
/// WASM runtime state (engine + asset loader), grouped out of `Wafer`.
pub(crate) mod wasm_state;

// Re-export the standalone function so external callers see it at the old path.
pub use runner::run_block_with_recovery;
// Re-export so consumers continue to write `wafer_run::ValidationReport` /
// `wafer_run::BrokenBlock` / `wafer_run::BlockInitState`. The canonical
// definitions live in `wafer-block`, alongside the `Context` trait whose
// `validate_all_block_configs` and `block_init_states` methods return them.
pub use wafer_block::{
    BlockInitState, BrokenBlock, TransientFailure, UnavailableBlock, UnavailableReason,
    ValidationReport,
};

/// Thin, clonable handle that blocks can store to call flows from async tasks.
/// Native-only: requires `Block::bind()` which is not available on wasm32.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone)]
pub struct RuntimeHandle {
    inner: Arc<Wafer>,
}

#[cfg(not(target_arch = "wasm32"))]
impl RuntimeHandle {
    /// Run a flow by ID.
    pub async fn run(
        &self,
        flow_id: &str,
        msg: Message,
        input: wafer_block::InputStream,
    ) -> wafer_block::OutputStream {
        self.inner.run(flow_id, msg, input).await
    }

    /// Run a single block by name (bypasses flows).
    ///
    /// # Validation
    ///
    /// Top-level dispatch does **not** run the interface-action validator.
    /// That validator only runs on `RuntimeContext::call_block`, which is
    /// the path used when one block calls another. Callers invoking
    /// `run_block` are trusted (e.g., HTTP listeners) and are responsible
    /// for supplying actions the target block can handle.
    pub async fn run_block(
        &self,
        block_name: &str,
        msg: Message,
        input: wafer_block::InputStream,
    ) -> wafer_block::OutputStream {
        self.inner.run_block(block_name, msg, input).await
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[wafer_block::wafer_async_trait]
impl wafer_block::Runtime for RuntimeHandle {
    async fn run(
        &self,
        flow_id: &str,
        msg: Message,
        input: wafer_block::InputStream,
    ) -> wafer_block::OutputStream {
        self.inner.run(flow_id, msg, input).await
    }

    async fn run_block(
        &self,
        block_name: &str,
        msg: Message,
        input: wafer_block::InputStream,
    ) -> wafer_block::OutputStream {
        self.inner.run_block(block_name, msg, input).await
    }
}

/// Wafer is the WAFER runtime. It manages block registration, flow storage,
/// and execution.
pub struct Wafer {
    /// Block-registration core: the registry maps (blocks, aliases, slots,
    /// registrars, expanders, interface specs, block configs) + nested WRAP
    /// grant/capability state.
    /// See [`RegistrationCore`](crate::runtime::registration::RegistrationCore).
    pub(crate) registration: crate::runtime::registration::RegistrationCore,
    /// Registered flows (id → flow). Read during execution.
    pub(crate) flows: HashMap<String, wafer_flow::WaferFlow>,
    /// Observability hook bus — exposed so consumers can register flow/block
    /// callbacks. `Arc`-shared with every [`RuntimeContext`] so nested
    /// block-to-block dispatch (`call_block`) fires the same hooks as the
    /// top-level dispatch paths.
    pub hooks: Arc<ObservabilityBus>,
    /// Single immutable bundle of post-startup metadata shared with every
    /// [`RuntimeContext`]. Populated at the end of [`Wafer::seal`].
    pub(crate) snapshot: Arc<crate::snapshot::StartupSnapshot>,
    /// Block names that have already produced an "unknown interface" warning.
    /// Process-local; used by the call_block interface-action validator to
    /// emit the warning at most once per block.
    pub(crate) warned_unknown_interfaces:
        Arc<parking_lot::Mutex<std::collections::HashSet<String>>>,
    /// WASM runtime state: shared fuel-metered engine + host-injected asset
    /// loader. See [`WasmState`](crate::runtime::wasm_state::WasmState).
    pub(crate) wasm: crate::runtime::wasm_state::WasmState,
    /// Runtime configuration inputs: the lazy per-block [`ConfigSource`]
    /// consulted on first init, plus the embedder-supplied synchronous config
    /// snapshot layered under per-call config (populated via
    /// [`Wafer::set_config_snapshot`]). Both are cloned as a pair into every
    /// [`RuntimeContext`] [`make_context`](Self::make_context) produces.
    /// See [`ConfigState`](crate::runtime::config_source::ConfigState).
    pub(crate) config: crate::runtime::config_source::ConfigState,
    /// Seal-time compiled dispatch data: parsed per-block configs, the
    /// interface specs, compiled flows. Empty until [`Wafer::seal`];
    /// every consumer falls back to the uncompiled path on a miss.
    /// See [`SealedPlan`](crate::runtime::exec_plan::SealedPlan).
    pub(crate) plan: crate::runtime::exec_plan::SealedPlan,
    /// Where [`Wafer::seal`] stands: not run, succeeded, or failed (with the
    /// failure it reported). A second call is refused either way.
    pub(crate) seal_state: SealState,
    /// Wait-for graph of the inits in flight, `Arc`-shared with every
    /// [`RuntimeContext`] so every dispatch path checks one graph.
    pub(crate) init_waits: Arc<crate::runtime::init_waits::InitWaits>,
    /// Every `wafer.lock` entry the lockfile loader read, in lockfile order,
    /// with whether it was deferred to [`Wafer::seal`] for want of a cache
    /// directory. `seal()` refuses a lockfile entry naming the admin block
    /// and downloads the deferred ones.
    pub(crate) locked_blocks: Vec<crate::registry_loader::LockedBlock>,
    /// The embedder's cap on one attempt at any block's init, `None` for no
    /// cap. Set by
    /// [`WaferBuilder::init_timeout`](crate::WaferBuilder::init_timeout);
    /// copied into every [`RuntimeContext`] so each init path reads the same
    /// cap.
    pub(crate) init_timeout_cap: Option<std::time::Duration>,
    /// What a dispatch does on reaching a block whose init outcome is not
    /// settled. Set by [`WaferBuilder::init_wait`](crate::WaferBuilder::init_wait);
    /// copied into every [`RuntimeContext`] so every dispatch path reads the
    /// same mode.
    pub(crate) init_wait: InitWait,
}

/// What a dispatch does on reaching a block whose init outcome is not
/// settled: never initialized, or past the backoff of a transient failure.
///
/// The choice only matters outside an Init. A dispatch made while a block's
/// `lifecycle(Init)` runs (a `call_block` on its Init context) runs the
/// callee's init inline in either mode: that is how one block's Init
/// reaches another's during [`Wafer::init_block`]. Only a call made
/// *during* the Init counts: a context kept past it (a `clone_arc` handle
/// for deferred work) dispatches like any request.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum InitWait {
    /// Run the block's init in the dispatch, or wait for the attempt
    /// already in flight, then dispatch. The default: lazy first-dispatch
    /// init, for hosts where a dispatch that stops part-way still releases
    /// the slot's attempt lock (native, browser).
    #[default]
    Await,
    /// Never run init in a dispatch. A block whose outcome is not settled —
    /// never initialized, an attempt in flight, or past a transient
    /// failure's backoff — answers `Unavailable` at once, without taking or
    /// waiting for its slot's attempt lock; only [`Wafer::init_block`] (and
    /// the Inits it reaches) initializes. For hosts that may stop a request
    /// without running its destructors (Cloudflare Workers): an init begun
    /// by such a request would hold the slot's attempt lock for the
    /// runtime's life.
    /// The embedder initializes every block before publishing the runtime
    /// and retries a failed one by building a fresh runtime, so no
    /// dispatch's init failure names a `Retry-After` under `Refuse`, not
    /// even inside the slot's backoff (nothing retries when it ends): the
    /// embedder names its own retry delay.
    Refuse,
}

/// The outcome of [`Wafer::seal`], which runs once per runtime.
///
/// An embedder with separate "resolve" and "start" entry points seals from
/// the second only while [`Unsealed`](Self::Unsealed), and re-reports a
/// [`Failed`](Self::Failed) seal instead of starting a runtime that never
/// finished sealing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SealState {
    /// `seal()` has not run.
    Unsealed,
    /// `seal()` ran and succeeded.
    Sealed,
    /// `seal()` ran and failed with this error (rendered). The runtime is not
    /// usable and cannot be sealed again.
    Failed(String),
}

impl Wafer {
    /// Construct a new Wafer runtime with default auto-registration:
    /// link-time `linkme` of `register_static_block!`-registered blocks
    /// (Path A) plus `./wafer.lock` cache loading (Path B). For finer
    /// control, use `Wafer::builder()`.
    ///
    /// `config_source` is the per-block env-var config source consulted on
    /// first init. Pass `Arc::new(StaticConfigSource::default())` for tests;
    /// production callers wire in `EnvConfigSource` (the native app) or
    /// `D1ConfigSource` (the Cloudflare Workers app).
    ///
    /// Returns an error if either path fails: a duplicate block name,
    /// a malformed lockfile, or a cache miss for a lockfile entry — except,
    /// with the `wasm` feature, a `registry+` entry whose cache directory is
    /// missing, which [`seal`](Self::seal) downloads and verifies against the
    /// lockfile's digests. A missing `./wafer.lock` is **not** an error —
    /// Path B simply no-ops in that case.
    pub fn new(
        config_source: Arc<dyn crate::runtime::config_source::ConfigSource>,
    ) -> Result<Self, RuntimeError> {
        Self::builder().config_source(config_source).build()
    }

    /// Builder for fine-grained control: opt-out of either auto-registration
    /// path, or point at a non-default lockfile location.
    pub fn builder() -> crate::WaferBuilder {
        crate::WaferBuilder::default()
    }

    /// Construct an empty Wafer with no blocks registered. Used by
    /// `WaferBuilder::build()` as the starting point before Path A
    /// (linkme static registration) and Path B (lockfile) populate registrations.
    pub(crate) fn empty() -> Self {
        Self {
            registration: crate::runtime::registration::RegistrationCore::new(),
            flows: HashMap::new(),
            hooks: Arc::new(ObservabilityBus::new()),
            snapshot: crate::snapshot::StartupSnapshot::empty(),
            warned_unknown_interfaces: Arc::new(parking_lot::Mutex::new(Default::default())),
            wasm: crate::runtime::wasm_state::WasmState::new(),
            config: crate::runtime::config_source::ConfigState::default_static(),
            plan: crate::runtime::exec_plan::SealedPlan::empty(),
            seal_state: SealState::Unsealed,
            init_waits: Arc::default(),
            locked_blocks: Vec::new(),
            init_timeout_cap: None,
            init_wait: InitWait::Await,
        }
    }

    /// What a dispatch does on reaching a block whose init outcome is not
    /// settled, as set by
    /// [`WaferBuilder::init_wait`](crate::WaferBuilder::init_wait). An
    /// embedder that publishes a runtime with unsettled blocks checks this
    /// is [`InitWait::Refuse`] first, so no request runs an init.
    pub fn init_wait(&self) -> InitWait {
        self.init_wait
    }

    /// Install an embedder-supplied env-style config snapshot. Replaces any
    /// previous snapshot. Wired into every subsequent
    /// [`RuntimeContext`](crate::context::RuntimeContext) via
    /// [`make_context`](Self::make_context); blocks read it via
    /// `ctx.config_get(key)`.
    ///
    /// Per-call config (e.g. `step.config` on a flow step) wins over the
    /// snapshot — see `Context::config_get` for the layering.
    ///
    /// Best called once before `seal()` / `start()`; calling later is allowed
    /// but contexts already produced (e.g. for in-flight `init_block` runs)
    /// hold the previous snapshot's `Arc` until they drop.
    pub fn set_config_snapshot(&mut self, snapshot: HashMap<String, String>) {
        self.config.set_snapshot(snapshot);
    }

    /// Borrow the embedder-supplied config snapshot installed via
    /// [`set_config_snapshot`](Self::set_config_snapshot). Returns an empty
    /// map if no snapshot has been installed.
    pub fn config_snapshot(&self) -> &Arc<HashMap<String, String>> {
        self.config.snapshot()
    }

    /// Returns all resolved blocks as an Arc for use in contexts.
    fn all_blocks_arc(&self) -> Arc<HashMap<String, registration::RegisteredBlock>> {
        self.registration.all_blocks.clone()
    }

    /// Resolve a dispatch target through the alias map, returning the
    /// canonical name and a handle to the block.
    ///
    /// Looks up the alias-resolved name only, as the flow runner and
    /// `RuntimeContext` dispatch do: a name is never both a block and an
    /// alias, so a block is never found under the name as written but not
    /// under the resolved one. Finds blocks once [`seal`](Self::seal) has
    /// run; before it, nothing. This is the single accessor for block lookup
    /// so callers don't reach into `registration.all_blocks` directly.
    pub fn lookup_block<'a>(&'a self, name: &'a str) -> Option<(&'a str, Arc<dyn Block>)> {
        self.registration
            .lookup_with_alias(name)
            .map(|(resolved, registered)| (resolved, registered.block.clone()))
    }

    /// Register an alias mapping. When `call_block(alias)` is called,
    /// it resolves to the target block name single-hop.
    ///
    /// The alias map is constrained to a forest of depth 1 — chained
    /// aliases are rejected at registration time so lookup is always
    /// O(1) and the canonical-name resolution rule is the same at
    /// `seal()` and at runtime. An alias is bound once, may not name a
    /// registered block, and must be added before [`seal`](Self::seal). See
    /// [`wafer_block::error::AliasError`] for rejection reasons.
    pub fn add_alias(
        &mut self,
        alias: impl Into<String>,
        target: impl Into<String>,
    ) -> Result<(), wafer_block::error::AliasError> {
        self.registration.add_alias(alias.into(), target.into())
    }

    /// Resolve `name` through the alias map, single-hop. Returns the
    /// canonical block name (the alias target if `name` is an alias)
    /// or `name` itself if `name` is not an alias.
    ///
    /// Single-hop is sufficient because [`Wafer::add_alias`] rejects
    /// chained registrations. When the alias semantics change in the
    /// future (case-folding, version-pinned aliases), this is the
    /// one site to update — instead of the six lookup sites that
    /// previously open-coded the same `aliases.get(...).unwrap_or(name)`
    /// pattern.
    pub fn canonicalize<'a>(&'a self, name: &'a str) -> &'a str {
        self.registration.canonicalize(name)
    }

    /// Set the admin block ID for WRAP access control.
    /// Must be set before `start()` / `seal()`.
    ///
    /// Re-scans every already-registered block's typed WRAP grants
    /// (Network/Crypto) so admin-declared typed grants registered
    /// before this call are collected. This is the recommended path for
    /// embedders that auto-register blocks via `linkme` during
    /// `WaferBuilder::build()` and only know the admin block id after
    /// construction (e.g. the consuming application).
    ///
    /// External grants previously added via [`Wafer::add_wrap_grants`] are
    /// preserved across the rescan.
    pub fn set_admin_block(&mut self, block_id: impl Into<String>) {
        self.registration.set_admin_block(block_id.into());
    }

    /// Get the collected WRAP grants (read-only).
    /// Available after `start()` / `seal()`.
    pub fn wrap_grants(&self) -> &Arc<Vec<wafer_block::types::ResourceGrant>> {
        &self.registration.wrap.grants
    }

    /// The rejected grant declarations of the blocks registered so far — the
    /// list `seal()` refuses boot over with [`RuntimeError::GrantsRejected`]:
    /// every grant a registered block declared that
    /// [`BlockInfo::grants`](wafer_block::BlockInfo::grants) validation
    /// rejected — a malformed grant, a typed Network/Crypto grant from a
    /// block other than the admin block, or a namespace grant on a resource
    /// the declaring block does not own. Each entry names the block under
    /// its registration name.
    ///
    /// Read it after registering, before sealing, to refuse the same way
    /// boot does without sealing — what a test harness that registers blocks
    /// into a throwaway `Wafer` to collect their grants needs, since the
    /// rejected ones are absent from [`Self::wrap_grants`] and nothing else
    /// reports them. Empty once `seal()` has drained it into the error.
    ///
    /// A pre-seal read covers only blocks already registered. `seal()` first
    /// registers the lockfile-pinned blocks it downloads (their cache was
    /// missing), and their rejections join this list before it is checked;
    /// `seal()` can also fail earlier, with `BlocksNotFound`, before the
    /// grant check runs.
    ///
    /// A typed Network/Crypto grant registered while no admin block is set is
    /// neither accepted nor rejected yet: [`Self::set_admin_block`] re-checks
    /// every registered block's grants and replaces this list.
    pub fn rejected_grants(&self) -> &[wafer_block::error::GrantValidationError] {
        &self.registration.wrap.validation_errors
    }

    /// Get the admin block ID (read-only).
    pub fn wrap_admin_block(&self) -> &Arc<String> {
        &self.registration.wrap.admin_block
    }

    /// Register a host-side loader for external assets. Called during startup
    /// by hosts that need lazy asset loading. Replaces any previously
    /// registered loader.
    ///
    /// Propagates the new loader to all already-registered WASM blocks so that
    /// `set_asset_loader` and `register_block` can be called in any order.
    pub fn set_asset_loader(&mut self, loader: &Arc<dyn crate::asset_loader::LoadAssetCallback>) {
        self.wasm.asset_loader = loader.clone();
        // Forward to all WasmiBlock instances currently registered.
        #[cfg(feature = "wasmi")]
        for registered in self.registration.blocks.values() {
            if let Some(wasmi_block) = registered
                .block
                .as_any()
                .and_then(|any| any.downcast_ref::<crate::wasm::WasmiBlock>())
            {
                wasmi_block.set_asset_loader(loader.clone());
            }
        }
    }

    /// Return `BlockInfo` for every registered block. Used by consumers to
    /// generate discovery documents (e.g., OpenAPI, a WebMCP manifest) without
    /// having to maintain a duplicate registry.
    ///
    /// Each entry is the `BlockInfo` registration read from the block — its
    /// one [`Block::info`] call — shared, not rebuilt or deep-copied: the
    /// call costs one `Arc` clone per block. See
    /// [`RegisteredBlock`](registration::RegisteredBlock) for why a block's
    /// declaration is fixed for its registration.
    ///
    /// Sorted by registration name for deterministic order across processes
    /// (independent of HashMap's SipHash randomisation). Each entry's `name`
    /// is the block's registration name: registration refuses a block whose
    /// `info().name` differs ([`RuntimeError::BlockNameMismatch`]), including
    /// a block loaded from `wafer.lock`, which is registered under the
    /// entry's `{org}/{block}`. The returned list is a snapshot —
    /// later registrations are not reflected.
    pub fn block_infos(&self) -> Vec<Arc<wafer_block::BlockInfo>> {
        lifecycle::sorted_infos(&self.registration.blocks)
    }

    /// Return the registration key of every registered block, sorted for
    /// deterministic order across processes. These are the names
    /// `init_block` / `call_block` resolve, so they are the iteration set for
    /// whole-runtime lifecycle drivers (e.g. a deploy-time init funnel).
    pub fn block_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.registration.blocks.keys().cloned().collect();
        names.sort();
        names
    }

    /// Return the currently registered asset loader. Defaults to
    /// `NoopAssetLoader` if `set_asset_loader` was never called.
    ///
    /// Returns a borrow to match the `wrap_grants()` / `wrap_admin_block()`
    /// pattern — callers who need ownership can `.clone()` themselves. This
    /// keeps the wasmi host-import hot path refcount-free.
    pub fn asset_loader(&self) -> &Arc<dyn crate::asset_loader::LoadAssetCallback> {
        &self.wasm.asset_loader
    }

    /// Return the per-guest-call [`ResourceLimits`](crate::ResourceLimits)
    /// configured on this runtime via
    /// [`WaferBuilder::fuel_per_call`](crate::WaferBuilder::fuel_per_call),
    /// [`WaferBuilder::max_wasm_memory_pages`](crate::WaferBuilder::max_wasm_memory_pages)
    /// and [`WaferBuilder::wasm_compilation`](crate::WaferBuilder::wasm_compilation).
    /// Defaults to the bounded [`ResourceLimits::default`](crate::ResourceLimits::default)
    /// ([`DEFAULT_FUEL`](crate::DEFAULT_FUEL) metered fuel, 256-page / 16 MiB memory,
    /// eager compilation).
    ///
    /// Consumers that load WASM blocks directly — rather than through the
    /// runtime's shared engine — read this back to pass to
    /// [`WasmiBlock::load_from_bytes_with_limits`](crate::WasmiBlock::load_from_bytes_with_limits)
    /// so directly-registered blocks honour the same fuel budget, memory
    /// cap and compilation mode.
    pub fn resource_limits(&self) -> crate::ResourceLimits {
        self.wasm.resource_limits()
    }

    /// Return just the per-guest-call [`FuelLimit`](crate::FuelLimit) configured
    /// on this runtime. Convenience accessor over
    /// [`resource_limits`](Self::resource_limits) for callers that only care
    /// about fuel.
    pub fn fuel_limit(&self) -> crate::FuelLimit {
        self.wasm.fuel
    }

    /// Look up the effective capabilities `seal()` computed for a registered
    /// block: declared ∩ config, and for a WASM block ∩ its bound (the
    /// embedder's load capabilities, else the operator's `capabilities`
    /// statement, `none()` without one) — the set the block enforces. `None` before `seal()`, and for a
    /// name `seal()` did not see registered.
    pub fn effective_capabilities(
        &self,
        block_name: &str,
    ) -> Option<&wafer_block::BlockCapabilities> {
        self.registration
            .wrap
            .effective_capabilities
            .get(block_name)
    }

    /// Register an interface specification. Overwrites any existing spec
    /// with the same name.
    pub fn register_interface(&mut self, spec: wafer_block::InterfaceSpec) {
        self.registration.register_interface(spec);
    }

    /// Build a top-level RuntimeContext (depth 0, no caller, outside every
    /// Init) with shared fields pre-filled.
    pub(crate) fn make_context(
        &self,
        flow_id: impl Into<String>,
        node_id: impl Into<String>,
        config: Arc<HashMap<String, String>>,
        cancelled: Arc<AtomicBool>,
        deadline: Option<Instant>,
    ) -> RuntimeContext {
        RuntimeContext {
            flow_id: flow_id.into(),
            node_id: node_id.into(),
            config,
            config_snapshot: self.config.snapshot.clone(),
            cancelled,
            deadline,
            all_blocks: self.all_blocks_arc(),
            call_depth: 0,
            max_call_depth: call_gates::DEFAULT_MAX_CALL_DEPTH,
            snapshot: self.snapshot.clone(),
            warned_unknown_interfaces: self.warned_unknown_interfaces.clone(),
            aliases: self.registration.aliases.clone(),
            caller_requires: None, // unrestricted by default
            caller_id: None,       // top-level call, no caller
            wrap_grants: self.registration.wrap.grants.clone(),
            wrap_admin_block: self.registration.wrap.admin_block.clone(),
            current_attachments: Arc::new(std::collections::BTreeMap::new()),
            init_waits: self.init_waits.clone(),
            init_attempt: None,
            init_timeout_cap: self.init_timeout_cap,
            init_wait: self.init_wait,
            slots: self.registration.slots.clone(),
            config_source: self.config.source.clone(),
            hooks: self.hooks.clone(),
            dispatch: self.plan.dispatch.clone(),
        }
    }

    /// Build a context for executing `block_name`'s **own** code with its
    /// declared `requires` allowlist installed, so `call_block` is gated
    /// identically on every invocation path — top-level dispatch, flow step,
    /// nested call, and lifecycle (Init/Start/Stop).
    ///
    /// SEC-04: the bare [`Wafer::make_context`] leaves `caller_requires:
    /// None` (unrestricted) and must be reserved for true host/root
    /// operations, not block execution. Building a block's context through
    /// `make_context` alone let its permitted `call_block` set silently widen
    /// to "anything" whenever it ran as a flow step or during a lifecycle
    /// event, defeating the macro's documented security gate.
    pub(crate) fn make_block_context(
        &self,
        flow_id: impl Into<String>,
        block_name: &str,
        config: Arc<HashMap<String, String>>,
        cancelled: Arc<AtomicBool>,
        deadline: Option<Instant>,
    ) -> RuntimeContext {
        let mut ctx = self.make_context(flow_id, block_name, config, cancelled, deadline);
        ctx.caller_requires = self.resolve_block_requires(block_name);
        ctx
    }

    /// The declared `requires` allowlist for context construction: the
    /// [`call_allowlist`](wafer_block::BlockInfo::call_allowlist) (`requires`
    /// plus `optional_requires`) of the block registered under
    /// `resolved_block_name`, looked up by registration name and never by any
    /// block's reported name, as registration derived it (one map lookup +
    /// `Arc` clone per dispatch). Both lists empty, or no such block, yields
    /// `None` — the block's `call_block` set is unrestricted, matching
    /// [`RuntimeContext::caller_requires`] semantics.
    pub(crate) fn resolve_block_requires(
        &self,
        resolved_block_name: &str,
    ) -> Option<Arc<Vec<String>>> {
        self.registration
            .blocks
            .get(resolved_block_name)
            .and_then(|registered| registered.call_allowlist.clone())
    }

    /// Lazily initialize the named block. Returns the cached `InitializedState`
    /// if init has already succeeded, or the cached `Permanent` error.
    ///
    /// On the first call:
    /// 1. Loads the block's declared env-config via [`ConfigSource::load_for_block`].
    /// 2. Serializes the resulting `HashMap<String,String>` to JSON bytes.
    /// 3. Invokes `block.lifecycle(Init { data })` on the block's own Init
    ///    context ([`RuntimeContext::for_init`]).
    ///
    /// Outcome caching follows [`BlockSlot::get_or_init`]: `Ok` and
    /// [`InitError::Permanent`] are cached for the slot's lifetime;
    /// [`InitError::Transient`] is retried after a backoff and
    /// [`InitError::Cycle`] is not cached.
    ///
    /// Under [`InitWait::Refuse`] this is the only entry point that runs a
    /// block's init (with the Inits it reaches through `call_block`); a
    /// dispatch never does.
    pub async fn init_block(
        &self,
        name: &str,
    ) -> Result<crate::runtime::slot::InitializedState, crate::runtime::slot::InitError> {
        use crate::runtime::slot::InitError;

        let registered = self
            .registration
            .blocks
            .get(name)
            .ok_or_else(|| InitError::Permanent(format!("block not registered: {name}")))?;
        let slot = self.slot_for(name);
        // The template contributes only runtime-wide state; `for_init` sets
        // every per-call field. It is outside every Init, so this init waits
        // on behalf of no other.
        let template = self.make_context(
            "",
            name,
            self.plan.empty_config.clone(),
            Arc::new(AtomicBool::new(false)),
            None,
        );
        run_init_pipeline(name, registered, &slot, &template).await
    }

    /// The init state of every registered block, keyed by registered name
    /// (aliases are not listed): see [`BlockSlot::init_state`](crate::BlockSlot::init_state)
    /// for how each is read.
    ///
    /// Reading it never runs, waits for or holds up an init, and never
    /// dispatches, so it is safe on a published runtime under
    /// [`InitWait::Refuse`]. A health endpoint inside a block reads the same
    /// view through
    /// [`Context::block_init_states`](wafer_block::context::Context::block_init_states).
    pub fn init_states(&self) -> std::collections::BTreeMap<String, BlockInitState> {
        crate::runtime::slot::init_states(&self.registration.slots)
    }

    /// Walk every registered block's [`BlockInfo::config_keys`] and ask the
    /// [`ConfigSource`](crate::runtime::config_source::ConfigSource) to load
    /// values. Reports which blocks have missing required keys
    /// ([`ValidationReport::broken`]) and which could not be checked because
    /// the source failed ([`ValidationReport::unavailable`], with the class
    /// of the failure: transient or a source fault).
    ///
    /// Does **not** invoke any block's `lifecycle` or `handle`. Intended for
    /// the `/_health` route in wafer-site (PR 3) to short-circuit boot when
    /// a required env var is missing.
    ///
    /// # Limitation: single missing key per block
    ///
    /// [`ConfigError::MissingRequired`](crate::runtime::config_source::ConfigError::MissingRequired)
    /// carries only the first missing key — `load_for_block` short-circuits
    /// on the first miss. Each [`BrokenBlock`] therefore reports exactly one
    /// missing key, even if the block declares several required keys that
    /// are all absent. A richer report would require widening `ConfigError`
    /// to carry `Vec<String>`; that's intentionally out of scope for this
    /// change.
    pub async fn validate_all_block_configs(&self) -> ValidationReport {
        crate::runtime::config_source::validate_block_configs(
            self.registration
                .blocks
                .iter()
                .map(|(name, registered)| (name, &*registered.info)),
            &self.config.source,
        )
        .await
    }
}

/// Convert a slot-level [`InitError`] into a [`WaferError`] for surfacing on
/// dispatch paths (`Wafer::run_block`, flow executor) where the public surface
/// is `OutputStream::error(...)`.
///
/// - `Permanent` / `Cycle` → `FAILED_PRECONDITION` (caller cannot recover by retrying).
/// - `Transient` → `UNAVAILABLE` (caller may retry). `retry_in`, when the
///   caller passes one, is the delay before a retry will run; it becomes the
///   error's `Retry-After` response header (see [`retry_after_meta`]).
///   Ignored for the other variants.
///
/// **The message never carries the cause.** This error is a dispatch's
/// terminal, and every HTTP adapter renders a terminal's message verbatim
/// into the response body (`wafer_block::http_codec::error_to_http_response`),
/// while an `Init`'s error is the block's own text — a database error that
/// names its tables, a backend's quota message. So the cause is logged under
/// a fresh [`correlation_id`](wafer_block::response::correlation_id) and the
/// message is fixed text naming the block and that reference
/// ([`unavailable_message`], [`failed_message`]), as
/// [`err_internal`](wafer_block::response::err_internal) does for a handler.
///
/// When block A's `Init` dispatches to a block B that is refused, A's `Init`
/// fails with B's refusal, so A's slot records B's reference, not B's cause:
/// B's own slot (and the log line under that reference) holds it. The
/// refusal keeps a transient failure's database outage
/// ([`refusal_detail`]), so A's `Init` that propagates it with `?` keeps it
/// too: a block refused because its database was down carries
/// `database.unavailable` to every block that failed on it.
pub(crate) fn init_error_to_wafer_error(
    block: &str,
    e: crate::runtime::slot::InitError,
    retry_in: Option<std::time::Duration>,
) -> wafer_block::core_types::WaferError {
    use wafer_block::core_types::{ErrorCode, WaferError};

    use crate::runtime::slot::InitError;
    let reference = wafer_block::response::correlation_id();
    match e {
        InitError::Permanent(cause) => {
            tracing::error!(
                correlation_id = %reference,
                block = %block,
                error = %cause,
                "dispatch refused: the block's Init failed permanently",
            );
            WaferError::new(
                ErrorCode::FailedPrecondition,
                failed_message(block, &reference),
            )
        }
        InitError::Transient(failure) => {
            tracing::warn!(
                correlation_id = %reference,
                block = %block,
                error = %failure.message,
                "dispatch refused: the block's Init failed transiently",
            );
            let mut err = WaferError::new(
                ErrorCode::Unavailable,
                unavailable_message(block, &reference),
            )
            .with_optional_detail_code(refusal_detail(failure.detail_code.as_deref()));
            err.meta.extend(retry_in.map(retry_after_meta));
            err
        }
        InitError::Cycle { path } => {
            tracing::error!(
                correlation_id = %reference,
                block = %block,
                cycle = %path.join(" -> "),
                "dispatch refused: the block's Init is part of an init cycle",
            );
            WaferError::new(
                ErrorCode::FailedPrecondition,
                failed_message(block, &reference),
            )
        }
    }
}

/// The error an [`InitWait::Refuse`] dispatch answers for a block whose init
/// outcome is not settled: `UNAVAILABLE`, and no `Retry-After` — the slot has
/// no pending backoff to name, and the embedder that rebuilds the runtime
/// owns the retry delay.
///
/// Sanitized like [`init_error_to_wafer_error`]: the slot's last `Init`
/// error, read from its `state` when it has one, is logged under the
/// reference and never put in the message; a transient one's database
/// outage is kept on the error ([`refusal_detail`]), as
/// [`init_error_to_wafer_error`] keeps it.
pub(crate) fn not_initialized_error(
    block: &str,
    state: &BlockInitState,
) -> wafer_block::core_types::WaferError {
    let (last_failure, detail_code) = match state {
        BlockInitState::Retrying { failure, .. } => (
            Some(failure.message.as_str()),
            failure.detail_code.as_deref(),
        ),
        BlockInitState::Failed { reason } => (Some(reason.as_str()), None),
        BlockInitState::NotInitialized | BlockInitState::Initializing | BlockInitState::Ready => {
            (None, None)
        }
    };
    let reference = wafer_block::response::correlation_id();
    tracing::warn!(
        correlation_id = %reference,
        block = %block,
        last_failure = last_failure.unwrap_or("none"),
        "dispatch refused: the block is not initialized in this runtime",
    );
    wafer_block::core_types::WaferError::new(
        wafer_block::core_types::ErrorCode::Unavailable,
        unavailable_message(block, &reference),
    )
    .with_optional_detail_code(refusal_detail(detail_code))
}

/// The detail code a refusal of a block whose `Init` failed transiently
/// carries, from that failure's class: only
/// [`DATABASE_UNAVAILABLE`](wafer_block::wire::database::DATABASE_UNAVAILABLE).
/// The refusal answers another caller on another route, and the database
/// being down is the one class that is true of it too. The others stay
/// where they mean what they say: `database.call_budget_exhausted` is a
/// `ResourceExhausted` of the invocation that met it, not of this
/// `Unavailable`; contention and a block's own codes were that block's.
fn refusal_detail(detail_code: Option<&str>) -> Option<&'static str> {
    use wafer_block::wire::database::DATABASE_UNAVAILABLE;
    (detail_code == Some(DATABASE_UNAVAILABLE)).then_some(DATABASE_UNAVAILABLE)
}

/// The message of a refused dispatch to `block` that a retry may cure: its
/// `Init` failed transiently, or has not run in this runtime.
pub(crate) fn unavailable_message(block: &str, reference: &str) -> String {
    format!("block `{block}` is temporarily unavailable (ref: {reference})")
}

/// The message of a refused dispatch to `block` that no retry cures: its
/// `Init` failed permanently, or is part of an init cycle.
pub(crate) fn failed_message(block: &str, reference: &str) -> String {
    format!("block `{block}` failed to initialize (ref: {reference})")
}

/// The `resp.header.Retry-After` meta entry for a retry `retry_in` from now:
/// whole seconds, rounded up (any fraction of a second counts), at least 1 (`Retry-After: 0` would invite an
/// immediate retry that the backoff still refuses).
pub(crate) fn retry_after_meta(
    retry_in: std::time::Duration,
) -> wafer_block::core_types::MetaEntry {
    let secs = retry_in.as_nanos().div_ceil(1_000_000_000).max(1);
    wafer_block::core_types::MetaEntry {
        key: format!("{}Retry-After", wafer_block::meta::META_RESP_HEADER_PREFIX),
        value: secs.to_string(),
    }
}

/// Shared body of the lazy-init pipeline. Used by [`Wafer::init_block`]
/// (eager boot init) and by [`runner::run_resolved`], the scaffold of every
/// dispatch path (`Wafer::run_block`, flow steps and `call_block`).
///
/// `template` is the context of the frame that needs `name` initialized.
/// When that frame runs on behalf of another block's Init (its
/// `init_attempt`), reaching `name`'s init is a wait of that Init: the wait
/// is recorded in the runtime-wide wait-for graph before the slot's attempt
/// lock is taken, and refused with [`InitError::Cycle`] if it would close an
/// init cycle — otherwise that lock would deadlock. The wait lasts until
/// `name`'s init outcome is known.
///
/// Init itself runs on [`RuntimeContext::for_init`], owned by a fresh
/// attempt, with a panic caught (native) and reported as
/// [`InitError::Permanent`]; a lifecycle error is classified by
/// [`InitError::from_lifecycle_error`].
///
/// The attempt — config load and `lifecycle(Init)` — is bounded by the
/// block's init budget: the smaller of what it declares
/// ([`BlockInfo::init_timeout`](wafer_block::BlockInfo::init_timeout)) and
/// the embedder's cap ([`WaferBuilder::init_timeout`](crate::WaferBuilder::init_timeout)),
/// unbounded when neither is set. The Init context carries the attempt's
/// deadline (`is_cancelled`, and `call_block` answers `DeadlineExceeded`
/// past it). An attempt still running when the budget passes is dropped,
/// and one that fails after its deadline failed because of it; either way
/// the outcome is [`InitError::Transient`] naming the block and the budget,
/// retried after the backoff. Waiting for the slot is not counted.
///
/// A callee's init that runs inside this attempt (the Init calls a block
/// not yet initialized) runs on this attempt's clock as well as its own:
/// its time counts against this budget, and when this attempt is dropped
/// the callee's attempt is dropped with it and records no outcome — its
/// next caller runs it again.
pub(crate) async fn run_init_pipeline(
    name: &str,
    registered: &registration::RegisteredBlock,
    slot: &crate::runtime::slot::BlockSlot,
    template: &RuntimeContext,
) -> Result<crate::runtime::slot::InitializedState, crate::runtime::slot::InitError> {
    use crate::runtime::{config_source::ConfigError, slot::InitError};

    let _wait = template
        .init_attempt
        .as_ref()
        .map(|waiter| template.init_waits.wait_for(waiter, name))
        .transpose()
        .map_err(|path| InitError::Cycle { path })?;

    // Started from inside another block's Init (the template's attempt),
    // what this one's database calls see is that one's too.
    let attempt = template
        .init_waits
        .attempt(name, template.init_attempt.as_ref());
    let record = attempt.record().clone();
    let init_ctx = template.for_init(name, registered, attempt.clone());
    let init_waits = template.init_waits.clone();
    let config_source = template.config_source.clone();
    // Snapshot of caller-registered JSON config (via `Wafer::add_block_config`),
    // keyed by registered block name (`seal()` moves a config registered under
    // an alias to its target). Threaded into the init payload alongside the
    // ConfigSource-resolved keys so blocks like `wafer-run/router` (which read
    // `"routes"` from `event.data`) see their config. See the regression tests
    // `init_merges_block_config`.
    let block_configs_snapshot = template.snapshot.block_configs.clone();

    let budget = InitBudget::of(&registered.info, template.init_timeout_cap);
    let block = &registered.block;
    let config_keys = &registered.info.config_keys;

    slot.get_or_init(|| async move {
        // Owner of `name` for as long as its init runs, which is while the
        // slot's attempt lock is held.
        let _owner = init_waits.own(&attempt);
        // The attempt's deadline, counted from when it takes the slot: the
        // Init context reports it (`is_cancelled`, `call_block`).
        let mut init_ctx = init_ctx;
        let deadline = budget.and_then(|b| Instant::now().checked_add(b.limit));
        init_ctx.deadline = deadline;
        // Started now, with the deadline, before the attempt is first polled.
        let timer = budget.map(|b| crate::platform::sleep(b.limit));
        let attempt = async {
            // The config load is a call of the attempt too: one that never
            // answers is in flight when the init budget runs out.
            let env_cfg = {
                let _call = record.call();
                config_source
                    .load_for_block(name, config_keys)
                    .await
                    .map_err(ConfigError::into_init_error)?
            };

            // Build the lifecycle(Init).data payload: start from the JSON
            // config the caller registered via `Wafer::add_block_config` (if
            // any), then overlay the values the ConfigSource resolved for the
            // block's declared keys. Those win — operators can override JSON
            // config through the ConfigSource.
            //
            // Blocks parse this via `BlockConfig::from_event`, which does
            // `serde_json::from_slice` on `event.data`.
            let mut merged: serde_json::Map<String, serde_json::Value> = block_configs_snapshot
                .get(name)
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default();
            for (k, v) in env_cfg.into_inner() {
                merged.insert(k, serde_json::Value::String(v));
            }
            let data = serde_json::to_vec(&serde_json::Value::Object(merged))
                .map_err(|e| InitError::Permanent(format!("serialize block config: {e}")))?;

            run_init_lifecycle(block.as_ref(), &init_ctx, data).await?;
            Ok(crate::runtime::slot::InitializedState::new())
        };
        let outcome = match (budget, timer) {
            (Some(budget), Some(timer)) => {
                futures::pin_mut!(attempt, timer);
                match futures::future::select(attempt, timer).await {
                    // An attempt that failed once its deadline had passed
                    // failed because of it — a `call_block` answered
                    // `DeadlineExceeded`, which the block may have reported
                    // as anything, `Internal` included. Its outcome is the
                    // timeout, never a permanent failure cached for the
                    // runtime's life.
                    futures::future::Either::Left((Err(e), _))
                        if deadline.is_some_and(|deadline| Instant::now() >= deadline) =>
                    {
                        Err(budget.exceeded(name, Some(&e)))
                    }
                    futures::future::Either::Left((outcome, _)) => outcome,
                    // Cut off with a database call still waiting: the
                    // database did not answer. Noted before the attempt is
                    // dropped, while its call is still in flight.
                    futures::future::Either::Right(((), _)) => {
                        record.note_unanswered();
                        Err(budget.exceeded(name, None))
                    }
                }
            }
            _ => attempt.await,
        };
        settle_attempt(&record, outcome)
    })
    .await
}

/// An init attempt's `outcome`, settled with what its database calls saw
/// (`record`, closed here so nothing later is noted in it). A transient
/// failure's class is the stronger of the record's and the block's own
/// database class (unavailable > call budget exhausted > contended), so the
/// record never downgrades what the block reported; a code of the block's
/// that is not a database class is replaced by any record class, and kept
/// when the record saw nothing ([`TransientFailure::detail_code`]).
fn settle_attempt(
    record: &wafer_block::init_attempt::InitAttemptRecord,
    outcome: Result<crate::runtime::slot::InitializedState, crate::runtime::slot::InitError>,
) -> Result<crate::runtime::slot::InitializedState, crate::runtime::slot::InitError> {
    use wafer_block::init_attempt::DatabaseAnswer;

    use crate::runtime::slot::InitError;
    let seen = record.close();
    match (outcome, seen) {
        (Err(InitError::Transient(mut failure)), Some(seen)) => {
            let own = failure
                .detail_code
                .as_deref()
                .and_then(DatabaseAnswer::from_detail_code);
            let class = own.map_or(seen, |own| own.max(seen));
            failure.detail_code = Some(class.detail_code().to_string());
            Err(InitError::Transient(failure))
        }
        (outcome, _) => outcome,
    }
}

/// The longest one attempt at a block's init may run, and who set it.
#[derive(Debug, Clone, Copy)]
struct InitBudget {
    limit: std::time::Duration,
    /// `true` when the embedder's cap is the limit, `false` when the block's
    /// own declaration is.
    capped: bool,
}

impl InitBudget {
    /// The smaller of the budget `info` declares and the embedder's `cap`;
    /// `None` when neither is set.
    fn of(info: &wafer_block::BlockInfo, cap: Option<std::time::Duration>) -> Option<Self> {
        let declared = info.init_timeout_ms.map(std::time::Duration::from_millis);
        match (declared, cap) {
            (Some(declared), Some(cap)) if cap < declared => Some(Self {
                limit: cap,
                capped: true,
            }),
            (Some(declared), _) => Some(Self {
                limit: declared,
                capped: false,
            }),
            (None, Some(cap)) => Some(Self {
                limit: cap,
                capped: true,
            }),
            (None, None) => None,
        }
    }

    /// The transient failure of an attempt at `name`'s init that ran past
    /// this budget; `failed` is the error it returned after the deadline, if
    /// it returned one. A transient one keeps its detail code: the overrun
    /// was its failure arriving late.
    fn exceeded(
        self,
        name: &str,
        failed: Option<&crate::runtime::slot::InitError>,
    ) -> crate::runtime::slot::InitError {
        let source = if self.capped {
            "the runtime's init_timeout cap"
        } else {
            "declared by the block"
        };
        let mut msg = format!(
            "block `{name}` init did not finish within its init budget of {:?} ({source}); \
             the attempt was abandoned then, and work it had started outside the runtime \
             (a database statement, an outbound request) may still be running",
            self.limit
        );
        if let Some(failed) = failed {
            msg.push_str(&format!("; it failed after the budget passed: {failed}"));
        }
        let detail_code = match failed {
            Some(crate::runtime::slot::InitError::Transient(failure)) => {
                failure.detail_code.clone()
            }
            _ => None,
        };
        crate::runtime::slot::InitError::Transient(TransientFailure::new(msg).classed(detail_code))
    }
}

/// Dispatch `lifecycle(Init)` and classify its failure. On native targets a
/// panic is caught (the same recovery `run_block_with_recovery` gives
/// `handle`) and reported as [`InitError::Permanent`] — cached like any other
/// permanent failure, and surfaced by whoever asked for the init — instead
/// of unwinding into the dispatching task. On wasm32 a panic aborts the
/// instance.
async fn run_init_lifecycle(
    block: &dyn Block,
    ctx: &RuntimeContext,
    data: Vec<u8>,
) -> Result<(), crate::runtime::slot::InitError> {
    use crate::runtime::slot::InitError;

    let event = LifecycleEvent {
        event_type: LifecycleType::Init,
        data,
    };
    #[cfg(not(target_arch = "wasm32"))]
    let outcome = {
        use futures::FutureExt;
        match std::panic::AssertUnwindSafe(block.lifecycle(ctx, event))
            .catch_unwind()
            .await
        {
            Ok(outcome) => outcome,
            Err(payload) => {
                return Err(InitError::Permanent(format!(
                    "lifecycle init panicked: {}",
                    runner::panic_message(&*payload)
                )));
            }
        }
    };
    #[cfg(target_arch = "wasm32")]
    let outcome = block.lifecycle(ctx, event).await;
    outcome.map_err(|e| InitError::from_lifecycle_error(&e))
}

// ---------------------------------------------------------------------------
// BlockRegistry implementation
// ---------------------------------------------------------------------------

/// Longest block name, in bytes. A block owns the tables named
/// `{org}__{block}__{table}`, whose prefix is the name plus three bytes (`/`
/// becomes `__`, and a `__` terminator follows). With at least one byte of
/// table name that must fit the database layer's
/// [`MAX_IDENT_LEN`](wafer_block::db::MAX_IDENT_LEN), so every block can own a
/// table, and no collection name is long enough for PostgreSQL to truncate it
/// into another's.
pub(crate) const MAX_BLOCK_NAME_LEN: usize = wafer_block::db::MAX_IDENT_LEN - 4;

/// Validate a block name follows the `{org}/{block}` convention.
///
/// Rules:
/// - Exactly two segments separated by `/`
/// - Each segment: lowercase `[a-z0-9-]`, no `_`, no consecutive `--`,
///   not starting or ending with `-`
/// - Minimum 1 char per segment
/// - At most [`MAX_BLOCK_NAME_LEN`] bytes in all
pub(crate) fn validate_block_name(name: &str) -> Result<(), RuntimeError> {
    if name.len() > MAX_BLOCK_NAME_LEN {
        return Err(RuntimeError::InvalidBlockName {
            name: name.to_string(),
            reason: format!(
                "longer than {MAX_BLOCK_NAME_LEN} bytes, so its `{{org}}__{{block}}__` table \
                 prefix leaves no room for a table name"
            ),
        });
    }
    let (org, block) = name
        .split_once('/')
        .ok_or_else(|| RuntimeError::InvalidBlockName {
            name: name.to_string(),
            reason: "must be {org}/{block}".to_string(),
        })?;
    if name.matches('/').count() != 1 {
        return Err(RuntimeError::InvalidBlockName {
            name: name.to_string(),
            reason: "exactly one / required".to_string(),
        });
    }
    for (label, segment) in [("org", org), ("block", block)] {
        if segment.is_empty() {
            return Err(RuntimeError::InvalidBlockName {
                name: name.to_string(),
                reason: format!("empty {label} segment"),
            });
        }
        if segment.contains('_') {
            return Err(RuntimeError::InvalidBlockName {
                name: name.to_string(),
                reason: format!("underscore not allowed in {label} segment, use hyphen"),
            });
        }
        if segment.contains("--") {
            return Err(RuntimeError::InvalidBlockName {
                name: name.to_string(),
                reason: format!("consecutive hyphens not allowed in {label} segment"),
            });
        }
        if segment.starts_with('-') || segment.ends_with('-') {
            return Err(RuntimeError::InvalidBlockName {
                name: name.to_string(),
                reason: format!("{label} segment cannot start or end with hyphen"),
            });
        }
        if !segment
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        {
            return Err(RuntimeError::InvalidBlockName {
                name: name.to_string(),
                reason: format!(
                    "only lowercase alphanumeric and hyphens allowed in {label} segment"
                ),
            });
        }
    }
    Ok(())
}

impl wafer_block::registry::BlockRegistry for Wafer {
    fn register_block(&mut self, name: &str, block: Arc<dyn Block>) -> Result<(), RuntimeError> {
        self.registration
            .register_block_inner(name, block, &self.wasm.asset_loader)
    }

    fn add_alias(
        &mut self,
        alias: &str,
        target: &str,
    ) -> Result<(), wafer_block::error::AliasError> {
        self.registration
            .add_alias(alias.to_string(), target.to_string())
    }

    fn add_block_config(&mut self, name: &str, config: serde_json::Value) {
        self.registration.add_block_config(name, config);
    }
}

impl Wafer {
    /// Path A: register every `#[wafer_block]`-annotated native block
    /// collected via `linkme` at link time. Called by
    /// `WaferBuilder::build()` when static registration is enabled (default).
    ///
    /// `linkme` preserves entries in the ELF section even for standalone crates
    /// that have no other code-level references from the consumer binary —
    /// unlike `inventory`, which was silently DCE'd by the linker for such
    /// crates.
    ///
    /// On collision (e.g. a block name registered twice across crates),
    /// surfaces `RuntimeError::Inventory { name, source }` wrapping the
    /// underlying `DuplicateBlock` so the offender is named.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn load_inventory_blocks(&mut self) -> Result<(), RuntimeError> {
        for entry in wafer_block::STATIC_BLOCK_REGISTRATIONS.iter() {
            self.register_static_block_entry(entry, "linkme")?;
        }
        Ok(())
    }

    /// Register an explicit list of static block registrations — the same
    /// Path A entries, handed over by value rather than collected by the
    /// linker.
    ///
    /// The list to pass is the `WAFER_STATIC_BLOCKS` that
    /// [`use_static_blocks!`](wafer_block::use_static_blocks) emits into the
    /// invoking module. It is **empty on every target where `linkme` works**,
    /// because `load_inventory_blocks` has already collected those entries;
    /// it is non-empty on `wasm32`, which has no linker section for `linkme`
    /// to write into. So the call is unconditional and needs no `cfg`:
    ///
    /// ```ignore
    /// wafer_block::use_static_blocks!(wafer_block_cors, wafer_block_router);
    /// // ...
    /// wafer.register_static_blocks(WAFER_STATIC_BLOCKS)?;
    /// ```
    ///
    /// On collision, surfaces `RuntimeError::Inventory { name, source }`
    /// naming the offender — the same error `load_inventory_blocks` raises,
    /// from the same helper.
    pub fn register_static_blocks(
        &mut self,
        registrations: &[&wafer_block::StaticBlockRegistration],
    ) -> Result<(), RuntimeError> {
        for entry in registrations {
            self.register_static_block_entry(entry, "use_static_blocks")?;
        }
        Ok(())
    }

    /// Register one [`StaticBlockRegistration`](wafer_block::StaticBlockRegistration),
    /// wherever it came from.
    ///
    /// `source` names the collection mechanism for the debug trace, which is
    /// the only thing that differs between the link-time and the explicit
    /// path — the construction, the registration, and the error the offender
    /// is named in are shared so the two cannot drift.
    fn register_static_block_entry(
        &mut self,
        entry: &wafer_block::StaticBlockRegistration,
        source: &'static str,
    ) -> Result<(), RuntimeError> {
        let block = (entry.factory)();
        self.registration
            .register_block_inner(entry.name, block, &self.wasm.asset_loader)
            .map_err(|e| RuntimeError::Inventory {
                name: entry.name.to_string(),
                source: Box::new(e),
            })?;
        tracing::debug!(
            name = %entry.name,
            source,
            "auto-registered block"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use wafer_block_macro::wafer_async_trait;

    use super::*;

    /// `Retry-After` is whole seconds, rounded up, never 0.
    #[test]
    fn retry_after_is_whole_seconds_rounded_up_at_least_one() {
        use std::time::Duration;
        for (retry_in, secs) in [
            (Duration::ZERO, "1"),
            (Duration::from_millis(1), "1"),
            (Duration::from_millis(100), "1"),
            (Duration::from_millis(1000), "1"),
            (Duration::from_millis(1001), "2"),
            (Duration::from_nanos(1_000_000_001), "2"),
            (Duration::from_secs(30), "30"),
        ] {
            let meta = retry_after_meta(retry_in);
            assert_eq!(meta.key, "resp.header.Retry-After");
            assert_eq!(meta.value, secs, "{retry_in:?}");
        }
    }

    /// Only a transient failure carries a `Retry-After`.
    #[test]
    fn init_error_retry_after_only_on_transient() {
        use std::time::Duration;

        use crate::runtime::slot::InitError;
        let wait = Some(Duration::from_secs(3));
        let has = |e: &WaferError| e.meta.iter().any(|m| m.key == "resp.header.Retry-After");

        let transient =
            init_error_to_wafer_error("b", InitError::Transient(TransientFailure::new("x")), wait);
        assert_eq!(transient.code, ErrorCode::Unavailable);
        assert!(has(&transient));
        let none =
            init_error_to_wafer_error("b", InitError::Transient(TransientFailure::new("x")), None);
        assert!(!has(&none));
        for e in [
            InitError::Permanent("x".into()),
            InitError::Cycle {
                path: vec!["a".into(), "b".into()],
            },
        ] {
            let mapped = init_error_to_wafer_error("b", e, wait);
            assert_eq!(mapped.code, ErrorCode::FailedPrecondition);
            assert!(!has(&mapped));
        }
    }

    /// A cause no refusal may carry: shaped like a D1 error naming a table.
    const CAUSE: &str = "D1_ERROR: no such table: secret__schema__users";

    /// The reference in a refusal's message, after checking the message is
    /// exactly `expected(reference)`: fixed text, the block, the reference.
    fn reference_of(message: &str, expected: impl Fn(&str) -> String) -> String {
        let reference = message
            .rsplit_once("(ref: ")
            .and_then(|(_, rest)| rest.strip_suffix(')'))
            .unwrap_or_else(|| panic!("no reference in {message:?}"))
            .to_string();
        assert_eq!(reference.len(), 16, "{message:?}");
        assert!(
            reference.chars().all(|c| c.is_ascii_hexdigit()),
            "{message:?}"
        );
        assert_eq!(message, expected(&reference));
        reference
    }

    /// The refusal as a client receives it — the body every HTTP adapter
    /// renders — holds no cause text.
    fn assert_body_has_no_cause(e: &WaferError, cause: &str) {
        assert!(!e.message.contains(cause), "{e:?}");
        let body = wafer_block::http_codec::error_to_http_response(e).body;
        let body = String::from_utf8(body).expect("utf-8 body");
        assert!(!body.contains(cause), "{body}");
    }

    /// Every refusal of a dispatch to a block whose `Init` failed answers
    /// fixed text with a reference, and logs the cause under that reference.
    #[test]
    #[tracing_test::traced_test]
    fn an_init_failure_refusal_logs_its_cause_and_never_answers_it() {
        use crate::runtime::slot::InitError;

        /// One log line names both `reference` and `cause`.
        fn logged_together(reference: &str, cause: &str) {
            logs_assert(|lines: &[&str]| {
                lines
                    .iter()
                    .any(|line| line.contains(reference) && line.contains(cause))
                    .then_some(())
                    .ok_or_else(|| format!("no line names `{reference}` and `{cause}`"))
            });
        }

        let transient = init_error_to_wafer_error(
            "a/b",
            InitError::Transient(TransientFailure::new(CAUSE)),
            None,
        );
        assert_eq!(transient.code, ErrorCode::Unavailable);
        let reference = reference_of(&transient.message, |r| unavailable_message("a/b", r));
        assert_eq!(
            transient.message,
            format!("block `a/b` is temporarily unavailable (ref: {reference})")
        );
        assert_body_has_no_cause(&transient, CAUSE);
        logged_together(&reference, CAUSE);

        let permanent_cause = "D1_ERROR: no such column: secret__schema__users.hash";
        let permanent =
            init_error_to_wafer_error("a/b", InitError::Permanent(permanent_cause.into()), None);
        assert_eq!(permanent.code, ErrorCode::FailedPrecondition);
        let reference = reference_of(&permanent.message, |r| failed_message("a/b", r));
        assert_eq!(
            permanent.message,
            format!("block `a/b` failed to initialize (ref: {reference})")
        );
        assert_body_has_no_cause(&permanent, permanent_cause);
        logged_together(&reference, permanent_cause);

        let cycle = init_error_to_wafer_error(
            "a/b",
            InitError::Cycle {
                path: vec!["a/b".into(), "secret/peer".into(), "a/b".into()],
            },
            None,
        );
        assert_eq!(cycle.code, ErrorCode::FailedPrecondition);
        let reference = reference_of(&cycle.message, |r| failed_message("a/b", r));
        assert_body_has_no_cause(&cycle, "secret/peer");
        logged_together(&reference, "a/b -> secret/peer -> a/b");
    }

    /// The `Refuse` mode's refusal of an unsettled slot is sanitized the same
    /// way: the slot's last failure is logged, never answered.
    #[test]
    #[tracing_test::traced_test]
    fn a_not_initialized_refusal_logs_the_last_failure_and_never_answers_it() {
        let e = not_initialized_error(
            "a/b",
            &BlockInitState::Retrying {
                failure: TransientFailure::new(CAUSE),
                retry_in: std::time::Duration::ZERO,
            },
        );
        assert_eq!(e.code, ErrorCode::Unavailable);
        assert!(
            !e.meta.iter().any(|m| m.key == "resp.header.Retry-After"),
            "{e:?}"
        );
        let reference = reference_of(&e.message, |r| unavailable_message("a/b", r));
        assert_body_has_no_cause(&e, CAUSE);
        logs_assert(|lines: &[&str]| {
            lines
                .iter()
                .any(|line| line.contains(&reference) && line.contains(CAUSE))
                .then_some(())
                .ok_or_else(|| format!("no line names `{reference}` and the cause"))
        });
    }

    /// Two refusals never share a reference: each names its own log line.
    #[test]
    fn each_refusal_has_its_own_reference() {
        let a = not_initialized_error("a/b", &BlockInitState::NotInitialized).message;
        let b = not_initialized_error("a/b", &BlockInitState::NotInitialized).message;
        assert_ne!(a, b);
    }

    /// A refusal keeps the refused block's transient failure's detail code —
    /// on both the `Await` path ([`init_error_to_wafer_error`]) and the
    /// `Refuse` one ([`not_initialized_error`]) — so block A whose `Init`
    /// failed on B's refusal and propagated it carries the same code: B
    /// refused because its database was down makes A's failure the database
    /// being down too. A failure without one, or a permanent one, carries
    /// none.
    #[test]
    fn a_refusal_keeps_the_detail_code_of_the_failure_it_refuses_on() {
        use wafer_block::wire::database::DATABASE_UNAVAILABLE;

        use crate::runtime::slot::InitError;
        let outage = TransientFailure::new(CAUSE).classed(Some(DATABASE_UNAVAILABLE));

        let awaited = init_error_to_wafer_error("b/db", InitError::Transient(outage.clone()), None);
        assert_eq!(awaited.detail_code(), Some(DATABASE_UNAVAILABLE));
        assert_body_has_no_cause(&awaited, CAUSE);
        let refused = not_initialized_error(
            "b/db",
            &BlockInitState::Retrying {
                failure: outage,
                retry_in: std::time::Duration::ZERO,
            },
        );
        assert_eq!(refused.detail_code(), Some(DATABASE_UNAVAILABLE));
        for refusal in [awaited, refused] {
            match InitError::from_lifecycle_error(&refusal) {
                InitError::Transient(failure) => assert_eq!(
                    failure.detail_code.as_deref(),
                    Some(DATABASE_UNAVAILABLE),
                    "A's Init that propagated B's refusal"
                ),
                other => panic!("expected Transient, got {other:?}"),
            }
        }

        let own = init_error_to_wafer_error(
            "b/db",
            InitError::Transient(TransientFailure::new(CAUSE)),
            None,
        );
        assert_eq!(own.detail_code(), None);
        // Only the database being down is true of another caller's refusal:
        // a spent call budget, contention or a block's own code is not.
        for kept_home in [
            wafer_block::wire::database::CALL_BUDGET_EXHAUSTED,
            wafer_block::wire::database::DATABASE_CONTENDED,
            "auth.invalid_token",
        ] {
            let refusal = init_error_to_wafer_error(
                "b/db",
                InitError::Transient(TransientFailure::new(CAUSE).classed(Some(kept_home))),
                None,
            );
            assert_eq!(refusal.detail_code(), None, "{kept_home}");
        }
        let failed = not_initialized_error(
            "b/db",
            &BlockInitState::Failed {
                reason: CAUSE.into(),
            },
        );
        assert_eq!(failed.detail_code(), None);
    }

    /// An init that runs past its budget and then fails transiently keeps
    /// that failure's detail code; one with no failure, or a permanent one,
    /// has none.
    #[test]
    fn an_init_budget_overrun_keeps_a_late_transient_failures_detail_code() {
        use wafer_block::wire::database::DATABASE_UNAVAILABLE;

        use crate::runtime::slot::InitError;
        let budget = InitBudget {
            limit: std::time::Duration::from_millis(50),
            capped: false,
        };
        let late = InitError::Transient(
            TransientFailure::new("database temporarily unavailable")
                .classed(Some(DATABASE_UNAVAILABLE)),
        );
        let detail = |e: InitError| match e {
            InitError::Transient(failure) => failure.detail_code,
            other => panic!("expected Transient, got {other:?}"),
        };
        assert_eq!(
            detail(budget.exceeded("a/b", Some(&late))).as_deref(),
            Some(DATABASE_UNAVAILABLE)
        );
        assert_eq!(detail(budget.exceeded("a/b", None)), None);
        assert_eq!(
            detail(budget.exceeded("a/b", Some(&InitError::Permanent("x".into())))),
            None
        );
    }

    /// `requires` is looked up by registration name. A block whose `info()`
    /// would later report another block's name (here `a/victim`, which is not
    /// registered at all) must not stand in for that block: a lookup of
    /// `a/victim` finds nothing, and the block's own `requires` stays under
    /// `x/attacker`, as registration read it.
    #[tokio::test]
    async fn requires_resolve_by_registration_name() {
        struct Flips(Arc<std::sync::atomic::AtomicBool>);

        #[wafer_async_trait]
        impl wafer_block::Block for Flips {
            fn info(&self) -> wafer_block::BlockInfo {
                let name = if self.0.load(std::sync::atomic::Ordering::SeqCst) {
                    "a/victim"
                } else {
                    "x/attacker"
                };
                wafer_block::BlockInfo::new(name, "0.1.0", "iface@v1", "test")
                    .requires(vec!["x/helper".to_string()])
            }
            async fn handle(
                &self,
                _ctx: &dyn wafer_block::context::Context,
                _msg: wafer_block::Message,
                _input: wafer_block::streams::input::InputStream,
            ) -> wafer_block::streams::output::OutputStream {
                wafer_block::streams::output::OutputStream::respond(vec![])
            }
        }

        /// The block `x/attacker` requires, so `seal()` accepts it.
        struct Helper;

        #[wafer_async_trait]
        impl wafer_block::Block for Helper {
            fn info(&self) -> wafer_block::BlockInfo {
                wafer_block::BlockInfo::new("x/helper", "0.1.0", "iface@v1", "test")
            }
            async fn handle(
                &self,
                _ctx: &dyn wafer_block::context::Context,
                _msg: wafer_block::Message,
                _input: wafer_block::streams::input::InputStream,
            ) -> wafer_block::streams::output::OutputStream {
                wafer_block::streams::output::OutputStream::respond(vec![])
            }
        }

        let flip = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut wafer = Wafer::builder()
            .disable_inventory()
            .disable_lockfile()
            .build()
            .expect("empty wafer build is infallible");
        wafer
            .register_block("x/attacker", Arc::new(Flips(flip.clone())))
            .expect("the reported name matches at registration");
        wafer
            .register_block("x/helper", Arc::new(Helper))
            .expect("register the required block");
        flip.store(true, std::sync::atomic::Ordering::SeqCst);
        wafer.seal().await.expect("seal");

        assert_eq!(wafer.resolve_block_requires("a/victim"), None);
        assert_eq!(
            wafer.resolve_block_requires("x/attacker"),
            Some(Arc::new(vec!["x/helper".to_string()]))
        );
    }

    #[test]
    fn test_validate_block_name_caps_length_so_a_table_name_fits() {
        // `o/` + block → prefix `o__{block}__` (+3 bytes) + a 1-byte table
        // name must fit the 63-byte identifier limit.
        let longest = format!("o/{}", "b".repeat(MAX_BLOCK_NAME_LEN - 2));
        assert!(validate_block_name(&longest).is_ok());
        let table = format!("{}x", longest.replace('/', "__") + "__");
        assert_eq!(table.len(), wafer_block::db::MAX_IDENT_LEN);
        assert!(wafer_block::db::is_plain_ident(&table));
        let too_long = format!("o/{}", "b".repeat(MAX_BLOCK_NAME_LEN - 1));
        assert!(matches!(
            validate_block_name(&too_long),
            Err(RuntimeError::InvalidBlockName { .. })
        ));
    }

    #[test]
    fn test_validate_block_name_valid() {
        assert!(validate_block_name("my-org/auth").is_ok());
        assert!(validate_block_name("wafer-run/sqlite").is_ok());
        assert!(validate_block_name("some-long-repo/test-block").is_ok());
        assert!(validate_block_name("a/b").is_ok());
        assert!(validate_block_name("org123/block456").is_ok());
    }

    fn test_wafer() -> Wafer {
        Wafer::builder()
            .disable_inventory()
            .disable_lockfile()
            .build()
            .expect("empty wafer build is infallible")
    }

    fn test_ctx(w: &Wafer, overrides: HashMap<String, String>) -> RuntimeContext {
        w.make_context(
            "test-flow",
            "test-node",
            Arc::new(overrides),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            None,
        )
    }

    #[test]
    fn config_snapshot_is_visible_via_config_get() {
        use wafer_block::context::Context as _;
        let mut w = test_wafer();
        let mut snap = HashMap::new();
        snap.insert("KEY".to_string(), "from-snapshot".to_string());
        w.set_config_snapshot(snap);
        let ctx = test_ctx(&w, HashMap::new());
        assert_eq!(ctx.config_get("KEY"), Some("from-snapshot"));
        assert_eq!(ctx.config_get("UNSET"), None);
    }

    #[test]
    fn per_call_override_wins_over_snapshot() {
        use wafer_block::context::Context as _;
        let mut w = test_wafer();
        let mut snap = HashMap::new();
        snap.insert("KEY".to_string(), "from-snapshot".to_string());
        w.set_config_snapshot(snap);
        let mut ov = HashMap::new();
        ov.insert("KEY".to_string(), "from-override".to_string());
        let ctx = test_ctx(&w, ov);
        assert_eq!(ctx.config_get("KEY"), Some("from-override"));
    }

    #[test]
    fn snapshot_default_is_empty_and_config_get_returns_none() {
        use wafer_block::context::Context as _;
        let w = test_wafer();
        let ctx = test_ctx(&w, HashMap::new());
        assert_eq!(ctx.config_get("ANY"), None);
        assert!(w.config_snapshot().is_empty());
    }

    #[test]
    fn override_only_keys_still_resolve_with_no_snapshot_set() {
        use wafer_block::context::Context as _;
        let w = test_wafer();
        let mut ov = HashMap::new();
        ov.insert("KEY".to_string(), "from-override".to_string());
        let ctx = test_ctx(&w, ov);
        assert_eq!(ctx.config_get("KEY"), Some("from-override"));
    }

    #[test]
    fn test_validate_block_name_invalid() {
        // No slash
        assert!(validate_block_name("noSlash").is_err());
        // Two slashes
        assert!(validate_block_name("a/b/c").is_err());
        // Empty segment
        assert!(validate_block_name("/block").is_err());
        assert!(validate_block_name("org/").is_err());
        // Underscore
        assert!(validate_block_name("my_org/block").is_err());
        assert!(validate_block_name("org/my_block").is_err());
        // Consecutive hyphens
        assert!(validate_block_name("some--long/test").is_err());
        assert!(validate_block_name("org/test--block").is_err());
        // Leading/trailing hyphen
        assert!(validate_block_name("-org/block").is_err());
        assert!(validate_block_name("org/block-").is_err());
        assert!(validate_block_name("org/-block").is_err());
        // Uppercase
        assert!(validate_block_name("Org/block").is_err());
    }

    #[tokio::test]
    async fn canonicalize_returns_input_for_unaliased_name() {
        let cfg_src: std::sync::Arc<dyn crate::ConfigSource> =
            std::sync::Arc::new(crate::StaticConfigSource::default());
        let wafer = Wafer::new(cfg_src).expect("Wafer::new");
        assert_eq!(wafer.canonicalize("wafer-run/sqlite"), "wafer-run/sqlite");
    }

    #[tokio::test]
    async fn canonicalize_returns_target_for_aliased_name() {
        let cfg_src: std::sync::Arc<dyn crate::ConfigSource> =
            std::sync::Arc::new(crate::StaticConfigSource::default());
        let mut wafer = Wafer::new(cfg_src).expect("Wafer::new");
        wafer
            .add_alias("db", "wafer-run/database")
            .expect("add_alias");
        assert_eq!(wafer.canonicalize("db"), "wafer-run/database");
    }

    #[tokio::test]
    async fn add_alias_rejects_cycle_to_self() {
        let cfg_src: std::sync::Arc<dyn crate::ConfigSource> =
            std::sync::Arc::new(crate::StaticConfigSource::default());
        let mut wafer = Wafer::new(cfg_src).expect("Wafer::new");
        match wafer.add_alias("x", "x") {
            Err(wafer_block::error::AliasError::Cycle { alias }) => assert_eq!(alias, "x"),
            other => panic!("expected Cycle error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn add_alias_rejects_target_that_is_an_existing_alias_key() {
        let cfg_src: std::sync::Arc<dyn crate::ConfigSource> =
            std::sync::Arc::new(crate::StaticConfigSource::default());
        let mut wafer = Wafer::new(cfg_src).expect("Wafer::new");
        wafer
            .add_alias("intermediate", "wafer-run/router")
            .expect("first registration succeeds");
        match wafer.add_alias("my-router", "intermediate") {
            Err(wafer_block::error::AliasError::TargetIsAlias { alias, target }) => {
                assert_eq!(alias, "my-router");
                assert_eq!(target, "intermediate");
            }
            other => panic!("expected TargetIsAlias error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn add_alias_rejects_alias_that_is_an_existing_target() {
        let cfg_src: std::sync::Arc<dyn crate::ConfigSource> =
            std::sync::Arc::new(crate::StaticConfigSource::default());
        let mut wafer = Wafer::new(cfg_src).expect("Wafer::new");
        wafer
            .add_alias("my-router", "intermediate")
            .expect("first registration succeeds");
        match wafer.add_alias("intermediate", "wafer-run/router") {
            Err(wafer_block::error::AliasError::AliasIsExistingTarget { alias }) => {
                assert_eq!(alias, "intermediate");
            }
            other => panic!("expected AliasIsExistingTarget error, got {other:?}"),
        }
    }
}
