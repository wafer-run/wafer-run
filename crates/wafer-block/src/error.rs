//! Typed error types for the WAFER runtime.
//!
//! Replaces the previous `Result<T, String>` pattern with structured errors
//! that callers can match on programmatically.

/// Errors that can occur during WAFER runtime operations.
///
/// The variants fall into three domains, marked by the section comments below:
///
/// - **Registration** (`DuplicateBlock`, `NameIsAlias`, `RegisteredAfterSeal`,
///   `InvalidBlockName`, `BlockNameMismatch`, `InvalidBlockInfo`, `Inventory`): raised while blocks are being added to a [`crate`]-level
///   registry — by the embedder, or by `seal()` for a block it downloads. They
///   name the offending block so the misconfiguration can be fixed at its
///   source.
/// - **Boot** (`AlreadySealed`, `GrantsRejected`, `BlocksNotFound`,
///   `DuplicateToolNames`, `DuplicateEndpointRoutes`, `BlockStart`): raised
///   after all blocks are registered. The first five come from `seal()`,
///   which validates the link graph as a whole; `BlockStart` comes from the
///   `Start` pass of `Wafer::start()`. All but `AlreadySealed` are the
///   *aggregating* variants: each wraps a `Vec` and renders every item
///   through [`render_boot_error_list`] so an operator sees all rejections /
///   unresolved references / failed blocks in a single error rather than
///   fixing them one at a time.
/// - **Operational** (`Config`, `Flow`, `Wasm`, `Registry`, `Lockfile`,
///   `BlockInit`): raised while loading/compiling block assets
///   or executing flows. They wrap a single failure with enough context to
///   trace the subsystem (config, flow engine, WASM loader, registry, etc.).
#[derive(Debug, thiserror::Error)]
pub enum RuntimeError {
    // ── Block registration ──────────────────────────────────────────────
    /// A block with the same name is already registered.
    #[error("block '{name}' already registered")]
    DuplicateBlock {
        /// The conflicting block name.
        name: String,
    },

    /// The name is already an alias. Registering a block under it would let
    /// one name mean two blocks: dispatch resolves the name to the alias's
    /// target, so the block registered under it could never be reached by
    /// that name.
    #[error("cannot register block '{name}': '{name}' is an alias of '{target}'")]
    NameIsAlias {
        /// The name the block was being registered under.
        name: String,
        /// The block the alias points at.
        target: String,
    },

    /// `seal()` has run on this runtime (successfully or not), so it takes
    /// no more blocks. Sealing snapshots the registered blocks and aliases
    /// that every dispatch resolves against; a block added afterwards would
    /// be unreachable, or reachable under a name the snapshot resolves
    /// differently. Register every block before sealing, or build a new
    /// runtime.
    #[error("cannot register block '{name}': seal() already ran on this runtime; register every block before sealing")]
    RegisteredAfterSeal {
        /// The name the block was being registered under.
        name: String,
    },

    /// Block name does not follow the `{org}/{block}` naming convention.
    #[error("invalid block name '{name}': {reason}")]
    InvalidBlockName {
        /// The offending name.
        name: String,
        /// Why the name was rejected.
        reason: String,
    },

    /// A block reports a `BlockInfo::name` other than the name it is being
    /// registered under. A block's identity is its registration name: WRAP
    /// grant ownership, the admin-block match and `requires` all key on it,
    /// so a block that names itself something else is refused rather than
    /// trusted — for a WASM guest the reported name is guest-controlled data.
    #[error("block registered as '{registered}' reports its name as '{reported}'; a block's BlockInfo::name must equal its registration name")]
    BlockNameMismatch {
        /// The name the block was being registered under.
        registered: String,
        /// The name the block's own `info()` reported.
        reported: String,
    },

    /// A block's declarations did not survive [`crate::BlockInfo::validate`]
    /// — a config var under a platform-reserved prefix (e.g.
    /// `WAFER_RUN_SHARED__`) or outside the block's own `{ORG}__{BLOCK}__`
    /// prefix, or an agent-tool name an MCP client would reject. Wraps the
    /// typed failure so callers can match on the specific cause.
    ///
    /// Boxed deliberately. This fires once, at registration, and its payload
    /// is the largest in the enum; storing it inline would widen every
    /// `Result<_, RuntimeError>` the runtime moves around on its hot paths.
    /// `From<BlockInfoError>` is implemented below so `?` still works.
    #[error(transparent)]
    InvalidBlockInfo(Box<crate::types::BlockInfoError>),

    // ── Block lifecycle ─────────────────────────────────────────────────
    /// A block failed during initialization (`lifecycle(Init)`).
    #[error("block '{name}' init failed: {reason}")]
    BlockInit {
        /// Block name.
        name: String,
        /// Cause of the init failure.
        reason: String,
    },

    /// One or more blocks failed `lifecycle(Start)`: they cannot do their job
    /// in this process, as `wafer-run/http-listener` cannot when its port is
    /// taken. `Wafer::run_start_lifecycle()` returns this after every block
    /// was sent `Start`; `Wafer::start()` stops every block again before it
    /// passes it on.
    #[error("{}", render_boot_error_list("block(s) failed to start", .0, render_block_start_error))]
    BlockStart(Vec<BlockStartError>),

    // ── Configuration ───────────────────────────────────────────────────
    /// Configuration error (parsing, serialization, file I/O).
    #[error("config error: {0}")]
    Config(String),

    // ── Flow ────────────────────────────────────────────────────────────
    /// Flow parse or validation error.
    #[error("flow error: {0}")]
    Flow(String),

    // ── WASM ────────────────────────────────────────────────────────────
    /// WASM compilation, linking, instantiation, or guest execution error.
    #[error("WASM error: {0}")]
    Wasm(String),

    // ── Registry / remote blocks ────────────────────────────────────────
    /// Error fetching, parsing, or resolving a remote block from the registry.
    #[error("registry error: {0}")]
    Registry(String),

    /// Error loading blocks from `wafer.lock` + cache (Path B).
    /// Carries a formatted message from the internal `LockLoaderError`
    /// in wafer-run (structured upstream, flattened here to keep wafer-block
    /// free of wafer-run / toml / wasmi deps).
    #[error("lockfile error: {0}")]
    Lockfile(String),

    /// Inventory registration of a block failed.
    #[error("inventory registration of '{name}' failed: {source}")]
    Inventory {
        /// Block name whose `inventory!` entry failed to register.
        name: String,
        /// Underlying registration failure.
        #[source]
        source: Box<RuntimeError>,
    },

    // ── Seal ────────────────────────────────────────────────────────────
    /// `seal()` was called on a runtime it had already run on, successfully
    /// or not. Sealing computes each block's capabilities once, from inputs
    /// the first pass consumes, so a second pass cannot reproduce the first;
    /// build a new runtime instead.
    #[error("seal() already ran on this runtime; build a new runtime to seal again")]
    AlreadySealed,

    // ── Grant validation ────────────────────────────────────────────────
    /// One or more block grant declarations were rejected during validation.
    /// `Wafer::seal()` (which `Wafer::start()` runs) returns this instead of
    /// silently dropping the grants; `Wafer::rejected_grants()` lists them
    /// before sealing.
    /// Remediation: relocate the grants to the block configured via
    /// `Wafer::set_admin_block(...)` or remove them.
    #[error("{}", render_boot_error_list("typed grant(s) rejected", .0, render_grant_rejection))]
    GrantsRejected(Vec<GrantValidationError>),

    // ── Block resolution (seal-time) ────────────────────────────────────
    /// One or more block references could not be resolved during
    /// `seal()`. Aggregated across flow steps, block configs (router
    /// routes) and every registered block's `requires`; the embedded
    /// `Vec` always has at least one entry.
    ///
    /// Dispatch to a block that is not registered (`run_block`,
    /// `call_block`, a flow step) fails with `ErrorCode::Unimplemented`
    /// rather than a typed `RuntimeError` variant; `BlocksNotFound` is
    /// reserved for the seal-time aggregator and carries source
    /// information so operators can find the link-graph cause inline.
    #[error("{}", render_boot_error_list("referenced block(s) not found", .0, render_block_reference_error))]
    BlocksNotFound(Vec<BlockReferenceError>),

    // ── Agent-tool names (seal-time) ────────────────────────────────────
    /// Two or more endpoints declare the same WebMCP agent-tool name.
    ///
    /// A WebMCP client registers tools by name, so a name claimed twice is
    /// ambiguous no matter which claimant "wins" — and the projection that
    /// builds the manifest (`wafer_core::discovery::generate_webmcp`) has no
    /// non-arbitrary way to pick one. Its own tie-break is per-manifest and
    /// therefore auth-scoped: a name claimed by a `Public` and an `Admin`
    /// endpoint is unambiguous in an anonymous caller's manifest, so the
    /// public endpoint is published there as the sole claimant while only an
    /// admin's manifest reports the collision. An agent below admin then
    /// binds the name to whichever endpoint shadows the other, with no
    /// diagnostic reaching it.
    ///
    /// That is a silent name-squat on a tool agents actually invoke, so the
    /// collision is refused here instead: `seal()` aggregates every
    /// duplicated name across every registered block and refuses boot, which
    /// makes the ambiguity impossible to deploy rather than something whose
    /// runtime consequences depend on who is asking. The per-manifest census
    /// in `generate_webmcp_report` stays as a safety net for a consumer that
    /// projects `BlockInfo`s this gate never saw.
    ///
    /// Remediation: rename one of the endpoints' `agent_tool(...)` names.
    #[error("{}", render_boot_error_list("duplicate agent tool name(s)", .0, render_duplicate_tool_name))]
    DuplicateToolNames(Vec<DuplicateToolNameError>),

    // ── Endpoint routes (seal-time) ─────────────────────────────────────
    /// Two or more endpoints declare the same method on the same route.
    ///
    /// Routes are compared in the one spelling request paths have
    /// ([`crate::canonical_pattern`]) and by
    /// [`crate::executor::route_shape`], so `GET /items/{id}` and
    /// `GET /items/{item_id}` are one route: every request one matches, the
    /// other matches too. Only one handler can
    /// answer such a request, and the discovery documents
    /// (`wafer_core::discovery::generate_openapi`) key operations by method
    /// and path, so the claimants would also describe one operation twice.
    /// `seal()` aggregates every collision across every registered block and
    /// refuses boot.
    ///
    /// Remediation: move or remove one of the endpoints.
    #[error("{}", render_boot_error_list("duplicate endpoint route(s)", .0, render_duplicate_endpoint_route))]
    DuplicateEndpointRoutes(Vec<DuplicateEndpointRouteError>),
}

impl From<crate::types::BlockInfoError> for RuntimeError {
    fn from(err: crate::types::BlockInfoError) -> Self {
        Self::InvalidBlockInfo(Box::new(err))
    }
}

/// Detail of a single grant-validation rejection from
/// `validate_and_collect_grants_for_block`. Aggregated into
/// `RuntimeError::GrantsRejected` so `Wafer::seal()` can refuse boot
/// with all rejections listed in one error.
#[derive(Debug, Clone)]
pub struct GrantValidationError {
    /// Block that declared the rejected grant.
    pub block: String,
    /// The grant that was rejected.
    pub grant: crate::types::ResourceGrant,
    /// Human-readable reason (e.g. "typed Storage grants may only be declared by the admin block").
    pub reason: String,
}

/// One block whose `lifecycle(Start)` failed, in
/// [`RuntimeError::BlockStart`].
#[derive(Debug, Clone)]
pub struct BlockStartError {
    /// Name the block is registered under.
    pub block: String,
    /// The error its `Start` returned.
    pub error: crate::core_types::WaferError,
    /// Why the block's `Init` failed, when it did, as
    /// [`BlockInitState`](crate::BlockInitState) reports it. A failed `Init`
    /// does not end the start by itself; it is often what `error` comes from.
    pub init_failure: Option<String>,
}

/// Rejection reasons surfaced by [`crate::registry::BlockRegistry::add_alias`]
/// when registering an alias would violate the depth-1 invariant on the
/// alias map.
#[derive(Debug, thiserror::Error)]
pub enum AliasError {
    /// `alias == target` — self-loop rejected.
    #[error("alias `{alias}` cannot target itself")]
    Cycle {
        /// The alias name that was registered against itself.
        alias: String,
    },
    /// `target` is already a key in the alias map; registering this would
    /// chain `alias → target → existing_target`.
    #[error("alias `{alias}` cannot target `{target}` because `{target}` is itself an alias")]
    TargetIsAlias {
        /// The alias name that was attempted to be registered.
        alias: String,
        /// The target name that is already an alias key.
        target: String,
    },
    /// `alias` is already the target of some other alias; registering this
    /// would chain `other_alias → alias → target`.
    #[error(
        "alias `{alias}` cannot be registered because it is already the target of another alias"
    )]
    AliasIsExistingTarget {
        /// The alias name whose registration was rejected.
        alias: String,
    },
    /// A block is registered under `alias`; the alias would shadow it, so
    /// one name would mean two blocks.
    #[error("alias `{alias}` cannot be registered because a block is registered under that name")]
    ShadowsBlock {
        /// The alias name, which is a registered block's name.
        alias: String,
    },
    /// `alias` is already an alias. An alias is bound once: re-pointing it
    /// would change what a name means after code has resolved it.
    #[error("alias `{alias}` is already an alias of `{target}`")]
    AlreadyAliased {
        /// The alias name.
        alias: String,
        /// The block it already points at.
        target: String,
    },
    /// `seal()` has run on this runtime, so it takes no more aliases. Sealing
    /// snapshots the blocks and aliases dispatch resolves against; an alias
    /// added afterwards would disagree with that snapshot.
    #[error("alias `{alias}` cannot be registered: seal() already ran on this runtime")]
    AfterSeal {
        /// The alias name whose registration was refused.
        alias: String,
    },
}

/// Where a missing block was referenced from. One source per entry on
/// [`BlockReferenceError::sources`]; the same missing block name can have
/// multiple sources (e.g. both a flow step and a router route).
///
/// Used inside [`RuntimeError::BlocksNotFound`] so operators can see the
/// link-graph cause of each missing block at boot time instead of having
/// to grep config files.
#[derive(Debug, Clone)]
pub enum BlockReferenceSource {
    /// Block was referenced from a flow step.
    Flow {
        /// Flow id (`flow.id`) that contains the step.
        flow_id: String,
        /// Zero-based index of the step within the innermost containing
        /// `Vec<Step>` — either `flow.steps` (if `parallel_path` is
        /// `None`) or the leaf `ParallelBranch.steps` reached by
        /// following `parallel_path` from the flow root.
        step_index: usize,
        /// The step's `id` field (mandatory on `wafer_flow::Step`).
        step_id: String,
        /// Path through nested `step.parallel[].steps[]` indirection.
        /// `None` for top-level flow steps. `Some([(outer, branch), …])`
        /// for nested steps; each pair is `(outer_step_index,
        /// branch_index)` from outermost to innermost.
        parallel_path: Option<Vec<(usize, usize)>>,
    },
    /// Block was referenced from another block's config. Generic shape
    /// emitted by [`crate::Block::collect_block_refs`]; the originating
    /// block controls the operator-facing `location` and `detail`
    /// strings.
    BlockConfig {
        /// Block-config key whose registered block emitted this
        /// reference. Stays as the operator wrote it (alias-preserving)
        /// so the error message points at the config entry they edited.
        from_block: String,
        /// Operator-facing locator inside the config (e.g.
        /// `"route /api/v1/users"`). From the originating block's
        /// `BlockConfigRef::location`.
        location: String,
        /// Optional operator-facing detail (e.g. `"GET"`). From
        /// `BlockConfigRef::detail`.
        detail: Option<String>,
    },
    /// Block was named in a registered block's `BlockInfo::requires`.
    Requires {
        /// Registration name of the block whose `requires` names the
        /// missing block.
        from_block: String,
    },
}

impl BlockReferenceSource {
    /// Constructor for a top-level flow-step reference. Equivalent to
    /// `BlockReferenceSource::Flow { ..., parallel_path: None }` but
    /// less verbose at call sites that don't need parallel-branch
    /// context.
    pub fn flow_step(
        flow_id: impl Into<String>,
        step_index: usize,
        step_id: impl Into<String>,
    ) -> Self {
        BlockReferenceSource::Flow {
            flow_id: flow_id.into(),
            step_index,
            step_id: step_id.into(),
            parallel_path: None,
        }
    }
}

/// One missing-block entry in [`RuntimeError::BlocksNotFound`].
/// Aggregated by `Wafer::seal()` so a single error lists every missing
/// reference.
#[derive(Debug, Clone)]
pub struct BlockReferenceError {
    /// Canonical block name (post-alias-resolution) that was referenced
    /// but not registered and not downloadable from the registry.
    pub name: String,
    /// Every place that referenced this missing block.
    pub sources: Vec<BlockReferenceSource>,
}

/// One duplicated agent-tool name in [`RuntimeError::DuplicateToolNames`].
/// Aggregated by `Wafer::seal()` so a single error lists every collision
/// with every endpoint that claims the name.
#[derive(Debug, Clone)]
pub struct DuplicateToolNameError {
    /// The agent-tool name more than one endpoint declared.
    pub name: String,
    /// Every endpoint claiming it, sorted by block then method then path so
    /// the rendered message is stable across boots (the block registry is a
    /// `HashMap`).
    pub claimants: Vec<AgentToolClaimant>,
}

/// One endpoint claiming an agent-tool name, named precisely enough to find
/// in source. Entry of [`DuplicateToolNameError::claimants`].
#[derive(Debug, Clone)]
pub struct AgentToolClaimant {
    /// Name of the block declaring the endpoint.
    pub block: String,
    /// HTTP method of the endpoint.
    pub method: crate::types::HttpMethod,
    /// URL path of the endpoint.
    pub path: String,
}

/// One route declared by more than one endpoint, in
/// [`RuntimeError::DuplicateEndpointRoutes`]. Aggregated by `Wafer::seal()`
/// so a single error lists every collision with every endpoint declaring it.
#[derive(Debug, Clone)]
pub struct DuplicateEndpointRouteError {
    /// HTTP method every claimant declares.
    pub method: crate::types::HttpMethod,
    /// The shared route in its one spelling, as
    /// [`crate::executor::route_shape`] renders it.
    pub route: String,
    /// Every endpoint declaring it, sorted by block then path so the rendered
    /// message is stable across boots (the block registry is a `HashMap`).
    pub claimants: Vec<RouteClaimant>,
}

/// One endpoint declaring a route. Entry of
/// [`DuplicateEndpointRouteError::claimants`].
#[derive(Debug, Clone)]
pub struct RouteClaimant {
    /// Name of the block declaring the endpoint.
    pub block: String,
    /// The endpoint's path as declared, placeholder names included.
    pub path: String,
}

/// One block reference declared by a block's own config. Returned by
/// [`crate::Block::collect_block_refs`] for each reference the
/// implementing block finds.
///
/// `seal()` wraps each entry in a [`BlockReferenceSource::BlockConfig`]
/// with the originating block-config key as `from_block`.
#[derive(Debug, Clone)]
pub struct BlockConfigRef {
    /// Canonical name of the referenced block (pre-alias-resolution).
    /// `seal()` canonicalizes this through `Wafer::canonicalize` before
    /// using it as the not-found key.
    pub target: String,
    /// Operator-facing locator inside the config, e.g.
    /// `"route /api/v1/users"`. Provider-controlled string — the
    /// implementing block chooses the phrasing.
    pub location: String,
    /// Optional operator-facing detail, e.g. `"GET"` or `"GET POST"`.
    /// Provider-controlled.
    pub detail: Option<String>,
}

/// Render a count-prefix + newline-joined bulleted list of boot-error
/// entries. Used by aggregated boot-error variants of [`RuntimeError`]
/// (e.g. [`RuntimeError::BlocksNotFound`], [`RuntimeError::GrantsRejected`])
/// for their `Display` output.
///
/// Output shape: `"{N} {label}:\n{entry_1}\n{entry_2}\n..."` where
/// each `entry_K` is the result of calling `render_entry` on the
/// corresponding item.
fn render_boot_error_list<T>(
    label: &str,
    items: &[T],
    render_entry: impl Fn(&T) -> String,
) -> String {
    format!(
        "{} {}:\n{}",
        items.len(),
        label,
        items
            .iter()
            .map(render_entry)
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

fn render_grant_rejection(e: &GrantValidationError) -> String {
    format!("  - block `{}`: {}", e.block, e.reason)
}

fn render_block_start_error(e: &BlockStartError) -> String {
    let failed = format!("  - block `{}`: {}", e.block, e.error);
    match &e.init_failure {
        Some(reason) => format!("{failed} ({reason})"),
        None => failed,
    }
}

fn render_duplicate_tool_name(e: &DuplicateToolNameError) -> String {
    format!(
        "  - `{}` claimed by {} endpoints:\n{}",
        e.name,
        e.claimants.len(),
        e.claimants
            .iter()
            .map(|c| format!("      \u{2022} block `{}` {} {}", c.block, c.method, c.path))
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

fn render_duplicate_endpoint_route(e: &DuplicateEndpointRouteError) -> String {
    format!(
        "  - {} {} declared by {} endpoints:\n{}",
        e.method,
        e.route,
        e.claimants.len(),
        e.claimants
            .iter()
            .map(|c| format!("      \u{2022} block `{}` {} {}", c.block, e.method, c.path))
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

fn render_block_reference_error(e: &BlockReferenceError) -> String {
    format!(
        "  - `{}`\n{}",
        e.name,
        e.sources
            .iter()
            .map(render_source)
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

fn render_source(src: &BlockReferenceSource) -> String {
    match src {
        BlockReferenceSource::Flow {
            flow_id,
            step_index,
            step_id,
            parallel_path,
        } => match parallel_path {
            None => {
                format!("      \u{2022} flow `{flow_id}` step {step_index} (`{step_id}`)")
            }
            Some(path) => {
                let mut s = format!("      \u{2022} flow `{flow_id}`");
                for (i, &(outer, branch)) in path.iter().enumerate() {
                    if i == 0 {
                        s.push_str(&format!(" step {outer} → branch {branch}"));
                    } else {
                        s.push_str(&format!(" → step {outer} → branch {branch}"));
                    }
                }
                s.push_str(&format!(" → step {step_index} (`{step_id}`)"));
                s
            }
        },
        BlockReferenceSource::BlockConfig {
            from_block,
            location,
            detail,
        } => detail.as_ref().map_or_else(
            || format!("      \u{2022} from block `{from_block}` {location}"),
            |d| format!("      \u{2022} from block `{from_block}` {location} {d}"),
        ),
        BlockReferenceSource::Requires { from_block } => {
            format!("      \u{2022} required by block `{from_block}`")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inventory_variant_renders() {
        // Use Lockfile(String) as the inner because PR β already added it,
        // so its shape is stable. Any other RuntimeError variant works equally.
        let inner = RuntimeError::Lockfile("collision".into());
        let e = RuntimeError::Inventory {
            name: "acme/widget".into(),
            source: Box::new(inner),
        };
        let s = e.to_string();
        assert!(
            s.contains("acme/widget"),
            "name should appear in display: {s}"
        );
        assert!(s.contains("inventory"), "should mention inventory: {s}");
    }

    #[test]
    fn grants_rejected_display_lists_all_blocks() {
        use crate::types::ResourceGrant;

        let err = RuntimeError::GrantsRejected(vec![
            GrantValidationError {
                block: "my-org/files".into(),
                grant: ResourceGrant::read_write("my-org/files", "*"),
                reason: "typed Storage grants may only be declared by the admin block".into(),
            },
            GrantValidationError {
                block: "example/foo".into(),
                grant: ResourceGrant::read_write("foo", "https://api.example.com"),
                reason: "typed Network grants may only be declared by the admin block".into(),
            },
        ]);
        let display = format!("{err}");
        assert!(
            display.contains("2 typed grant(s) rejected"),
            "display: {display}"
        );
        assert!(display.contains("my-org/files"), "display: {display}");
        assert!(display.contains("example/foo"), "display: {display}");
        assert!(display.contains("typed Storage"), "display: {display}");
        assert!(display.contains("typed Network"), "display: {display}");
    }

    #[test]
    fn block_start_renders_every_block_with_its_error() {
        use crate::core_types::{ErrorCode, WaferError};

        let err = RuntimeError::BlockStart(vec![
            BlockStartError {
                block: "org/listener".into(),
                error: WaferError::new(ErrorCode::Unavailable, "cannot listen on 127.0.0.1:80"),
                init_failure: None,
            },
            BlockStartError {
                block: "org/queue".into(),
                error: WaferError::new(ErrorCode::FailedPrecondition, "not initialized"),
                init_failure: Some("lifecycle init failed: Unavailable: no broker".into()),
            },
        ]);
        assert_eq!(
            err.to_string(),
            "2 block(s) failed to start:\n  \
             - block `org/listener`: Unavailable: cannot listen on 127.0.0.1:80\n  \
             - block `org/queue`: FailedPrecondition: not initialized \
             (lifecycle init failed: Unavailable: no broker)",
        );
    }

    #[test]
    fn alias_error_display_messages() {
        let cycle = super::AliasError::Cycle {
            alias: "x".to_string(),
        };
        let target_is_alias = super::AliasError::TargetIsAlias {
            alias: "a".to_string(),
            target: "b".to_string(),
        };
        let alias_is_existing_target = super::AliasError::AliasIsExistingTarget {
            alias: "y".to_string(),
        };

        assert_eq!(
            super::AliasError::AlreadyAliased {
                alias: "db".to_string(),
                target: "a/y".to_string(),
            }
            .to_string(),
            "alias `db` is already an alias of `a/y`",
        );
        assert_eq!(
            super::AliasError::AfterSeal {
                alias: "db".to_string(),
            }
            .to_string(),
            "alias `db` cannot be registered: seal() already ran on this runtime",
        );
        assert_eq!(
            RuntimeError::RegisteredAfterSeal {
                name: "a/x".to_string(),
            }
            .to_string(),
            "cannot register block 'a/x': seal() already ran on this runtime; register every \
             block before sealing",
        );
        let shadows_block = super::AliasError::ShadowsBlock {
            alias: "a/x".to_string(),
        };
        assert_eq!(
            shadows_block.to_string(),
            "alias `a/x` cannot be registered because a block is registered under that name",
        );
        assert_eq!(
            RuntimeError::NameIsAlias {
                name: "a/x".to_string(),
                target: "a/y".to_string(),
            }
            .to_string(),
            "cannot register block 'a/x': 'a/x' is an alias of 'a/y'",
        );

        assert_eq!(cycle.to_string(), "alias `x` cannot target itself");
        assert_eq!(
            target_is_alias.to_string(),
            "alias `a` cannot target `b` because `b` is itself an alias",
        );
        assert_eq!(
            alias_is_existing_target.to_string(),
            "alias `y` cannot be registered because it is already the target of another alias",
        );
    }

    #[test]
    fn blocks_not_found_renders_aggregated_message() {
        let err = RuntimeError::BlocksNotFound(vec![
            BlockReferenceError {
                name: "org/missing-a".to_string(),
                sources: vec![
                    BlockReferenceSource::flow_step("my-flow", 2, "call-thing"),
                    BlockReferenceSource::BlockConfig {
                        from_block: "wafer-run/router".to_string(),
                        location: "route /users/{id}".to_string(),
                        detail: Some("GET".to_string()),
                    },
                ],
            },
            BlockReferenceError {
                name: "org/missing-b".to_string(),
                sources: vec![BlockReferenceSource::BlockConfig {
                    from_block: "my-router".to_string(),
                    location: "route /x".to_string(),
                    detail: None,
                }],
            },
        ]);
        let msg = format!("{err}");
        assert!(
            msg.starts_with("2 referenced block(s) not found:"),
            "got: {msg}"
        );
        assert!(msg.contains("- `org/missing-a`"), "got: {msg}");
        assert!(
            msg.contains("flow `my-flow` step 2 (`call-thing`)"),
            "got: {msg}"
        );
        assert!(
            msg.contains("from block `wafer-run/router` route /users/{id} GET"),
            "got: {msg}"
        );
        assert!(msg.contains("- `org/missing-b`"), "got: {msg}");
        assert!(
            msg.contains("from block `my-router` route /x"),
            "got: {msg}"
        );
    }

    #[test]
    fn duplicate_tool_names_renders_every_claimant() {
        use crate::types::HttpMethod;

        let err = RuntimeError::DuplicateToolNames(vec![DuplicateToolNameError {
            name: "get_thing".to_string(),
            claimants: vec![
                AgentToolClaimant {
                    block: "org/shop".to_string(),
                    method: HttpMethod::Get,
                    path: "/b/shop/thing".to_string(),
                },
                AgentToolClaimant {
                    block: "org/shop-admin".to_string(),
                    method: HttpMethod::Get,
                    path: "/b/shop/admin/thing".to_string(),
                },
            ],
        }]);
        let msg = format!("{err}");
        assert!(
            msg.starts_with("1 duplicate agent tool name(s):"),
            "got: {msg}"
        );
        // Both claimants must be named: an operator fixing the collision has
        // to know which two endpoints to look at, not just that one exists.
        assert!(
            msg.contains("`get_thing` claimed by 2 endpoints"),
            "got: {msg}"
        );
        assert!(
            msg.contains("block `org/shop` GET /b/shop/thing"),
            "got: {msg}"
        );
        assert!(
            msg.contains("block `org/shop-admin` GET /b/shop/admin/thing"),
            "got: {msg}"
        );
    }

    #[test]
    fn render_source_renders_parallel_path_chain() {
        let src = super::BlockReferenceSource::Flow {
            flow_id: "my-flow".to_string(),
            step_index: 4,
            step_id: "leaf".to_string(),
            parallel_path: Some(vec![(2, 0), (3, 1)]),
        };
        let rendered = super::render_source(&src);
        assert_eq!(
            rendered,
            "      \u{2022} flow `my-flow` step 2 → branch 0 → step 3 → branch 1 → step 4 (`leaf`)",
        );
    }

    #[test]
    fn render_source_renders_top_level_flow_step_unchanged() {
        let src = super::BlockReferenceSource::flow_step("my-flow", 2, "call-thing");
        let rendered = super::render_source(&src);
        assert_eq!(
            rendered,
            "      \u{2022} flow `my-flow` step 2 (`call-thing`)",
        );
    }

    #[test]
    fn render_source_renders_requires_variant() {
        let src = super::BlockReferenceSource::Requires {
            from_block: "wafer-run/web".to_string(),
        };
        assert_eq!(
            super::render_source(&src),
            "      \u{2022} required by block `wafer-run/web`",
        );
    }

    #[test]
    fn render_source_renders_block_config_variant() {
        let with_detail = super::BlockReferenceSource::BlockConfig {
            from_block: "wafer-run/router".to_string(),
            location: "route /api/v1/users".to_string(),
            detail: Some("GET".to_string()),
        };
        assert_eq!(
            super::render_source(&with_detail),
            "      \u{2022} from block `wafer-run/router` route /api/v1/users GET",
        );

        let no_detail = super::BlockReferenceSource::BlockConfig {
            from_block: "my-router".to_string(),
            location: "route /x".to_string(),
            detail: None,
        };
        assert_eq!(
            super::render_source(&no_detail),
            "      \u{2022} from block `my-router` route /x",
        );
    }

    #[test]
    fn render_boot_error_list_shape() {
        let items = vec!["alpha".to_string(), "beta".to_string(), "gamma".to_string()];
        let rendered =
            super::render_boot_error_list("widget(s) failed", &items, |s| format!("  - {s}"));
        assert_eq!(
            rendered,
            "3 widget(s) failed:\n  - alpha\n  - beta\n  - gamma",
        );
    }

    #[test]
    fn render_boot_error_list_zero_items() {
        let items: Vec<String> = Vec::new();
        let rendered =
            super::render_boot_error_list("nothing happened", &items, |s| format!("- {s}"));
        assert_eq!(rendered, "0 nothing happened:\n");
    }
}
