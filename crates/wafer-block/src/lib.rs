//! Shared types, traits, and macros for WAFER block authors.
//!
//! This crate provides the core types used by both the WAFER runtime (`wafer-run`)
//! and the WASM guest SDK (`wafer-sdk`). Block authors depend on this crate for
//! type definitions, and optionally use the `#[wafer_block]` proc macro for
//! reduced boilerplate.

#![warn(missing_docs)]

pub mod abi;
pub mod codec;
pub mod core_types;
pub mod error;
pub mod http_codec;
pub mod meta;
pub mod types;
pub mod wire;

// Re-export the proc macro.
// Re-export core types at crate root.
pub use core_types::{
    Attachment, ErrorCode, InstanceMode, LifecycleEvent, LifecycleType, Message, MetaEntry,
    WaferError,
};
pub use meta::*;
// Re-export runtime-specific types (needed by block authors for BlockInfo etc.)
pub use types::{
    ActionSpec, AgentTool, AuthLevel, BlockCategory, BlockEndpoint, BlockInfo, BlockInfoError,
    BlockRuntime, CollectionSchema, ConfigVar, ExternalAsset, FieldSchema, GrantWrite, HttpMethod,
    IndexSchema, InputType, InterfaceSpec, MetaGet, MetaSet, RequestAction, ResourceAccess,
    ResourceGrant, ResourceType, SkillTool, WAFER_RUN_SHARED_PREFIX,
};
pub use wafer_block_macro::{wafer_async_trait, wafer_block};

// All modules below are now wasm32-compatible: streams use
// `spawn_producer` (tokio::spawn on native; on wasm32, spawn_local through the
// installed spawn wrapper, if any — see `spawn`), and other
// modules either never used tokio or use only wasm32-safe tokio primitives
// (channels, CancellationToken).
pub mod block;
pub mod capabilities;
pub mod common;
pub mod compat;
pub mod config;
pub mod context;
pub mod db;
pub mod executor;
pub mod hash;
pub mod init_attempt;
pub mod init_state;
pub mod interfaces;
pub mod introspection;
pub mod lockfile;
pub mod registry;
pub mod response;
pub mod runtime;
pub mod spawn;
pub mod static_registration;
pub mod stream;
pub mod streams;
pub mod validation;
pub mod wrap;

pub use block::Block;
pub use capabilities::{Allowlist, BlockCapabilities};
pub use common::{ServiceName, ServiceOp};
pub use compat::{MaybeSend, MaybeSync};
pub use config::{BlockConfig, DispatchTarget};
pub use context::{declarations, Context};
pub use error::{BlockConfigRef, RuntimeError};
pub use executor::{
    canonical_pattern, extract_path_vars, match_path, matches_pattern, route_shape,
};
#[cfg(not(target_arch = "wasm32"))]
pub use hash::expand_env_vars;
pub use hash::{hex_encode, sha256, sha256_hex};
pub use init_state::{BlockInitState, TransientFailure};
pub use introspection::FlowIntrospection;
// Re-export linkme so `register_static_block!` expansions in consumer crates
// can refer to `$crate::linkme` without adding linkme to their own Cargo.toml.
#[cfg(not(target_arch = "wasm32"))]
pub use linkme;
pub use registry::BlockRegistry;
pub use response::{
    err_bad_request, err_conflict, err_forbidden, err_internal, err_internal_no_cause,
    err_not_found, err_unauthorized, ok_empty, ok_json, ResponseBuilder,
};
pub use runtime::Runtime;
pub use spawn::spawn_producer;
pub use static_registration::StaticBlockRegistration;
#[cfg(not(target_arch = "wasm32"))]
pub use static_registration::STATIC_BLOCK_REGISTRATIONS;
pub use stream::StreamEvent;
pub use streams::{
    input::InputStream,
    output::{
        BufferedResponse, OutputSink, OutputStream, SinkClosed, SinkSendError, TerminalNotResponse,
    },
};
pub use validation::{
    unknown_flow_config_keys, BrokenBlock, UnavailableBlock, UnavailableReason, ValidationReport,
};

/// Register a block at link time via `linkme`.
///
/// This macro inserts a [`StaticBlockRegistration`] entry into the
/// [`STATIC_BLOCK_REGISTRATIONS`] distributed slice. The linker includes the
/// entry in the final binary regardless of whether any code-level symbol from
/// the crate is otherwise referenced — the key property that makes this safe
/// for standalone `wafer-block-*` crates (unlike `inventory::submit!`, which
/// was silently dropped by the linker when no other symbol from the crate was
/// reachable).
///
/// ## Usage
///
/// ```rust,ignore
/// wafer_block::register_static_block!("my-org/my-block", MyBlockType);
/// ```
///
/// The type `$ty` must implement [`Block`] and have a `fn new() -> Self`
/// constructor.
///
/// ## Escape hatch
///
/// If the block type requires a non-`new()` factory (e.g. it needs runtime
/// config to construct), you can use the `linkme` attribute directly against
/// `wafer_block::STATIC_BLOCK_REGISTRATIONS` with `#[linkme(crate = $crate::linkme)]`.
/// That is an internal API — prefer wrapping the config in the block's
/// `Block::setup` lifecycle instead. It also leaves the entry to the linker:
/// on Windows with the GNU toolchain only this macro keeps it.
///
/// ## `wasm32`
///
/// `linkme` needs a linker section, and `wasm32` has none, so there the
/// macro emits a plain `pub const __WAFER_STATIC_BLOCK` instead of a slice
/// entry. [`use_static_blocks!`] reads those by path and hands them to
/// `Wafer::register_static_blocks`. One consequence: on `wasm32` a crate may
/// invoke this macro **once**, since a second invocation would define
/// `__WAFER_STATIC_BLOCK` twice. Native builds are unaffected — the slice
/// takes any number.
#[cfg(not(target_arch = "wasm32"))]
#[macro_export]
macro_rules! register_static_block {
    ($name:expr, $ty:ty) => {
        const _: () = {
            #[$crate::linkme::distributed_slice($crate::STATIC_BLOCK_REGISTRATIONS)]
            #[linkme(crate = $crate::linkme)]
            static REGISTRATION: $crate::StaticBlockRegistration =
                $crate::StaticBlockRegistration {
                    name: $name,
                    factory: || {
                        ::std::sync::Arc::new(<$ty>::new()) as ::std::sync::Arc<dyn $crate::Block>
                    },
                };

            // GNU ld for Windows drops a section that nothing refers to, and
            // nothing refers to a `linkme` entry: the slice finds its entries
            // by where they lie. So this item refers to the entry, from a
            // section that linker always keeps: the functions the C runtime
            // calls before `main`. Remove it when `linkme` keeps its entries
            // there itself (dtolnay/linkme#25).
            //
            // The reference reaches the linker in every profile: `#[used]`
            // keeps the item in the object file, and a volatile read is
            // guaranteed not to be elided. MSVC's linker keeps the entries
            // without it: `scripts/check.sh windows` tests both.
            #[cfg(all(windows, target_env = "gnu"))]
            #[used]
            #[link_section = ".CRT$XCU"]
            static KEEP_REGISTRATION: extern "C" fn() = {
                extern "C" fn read_registration() {
                    // SAFETY: a field of a static is valid to read.
                    unsafe { ::core::ptr::read_volatile(&raw const REGISTRATION.name) };
                }
                read_registration
            };
        };
    };
}

/// `wasm32` arm — `linkme` has no link section here, so the registration is
/// a plain item that [`use_static_blocks!`] references by path. See the
/// native arm's docs for the one-per-crate consequence.
#[cfg(target_arch = "wasm32")]
#[macro_export]
macro_rules! register_static_block {
    ($name:expr, $ty:ty) => {
        /// This crate's static block registration, for `use_static_blocks!`.
        #[doc(hidden)]
        pub const __WAFER_STATIC_BLOCK: $crate::StaticBlockRegistration =
            $crate::StaticBlockRegistration {
                name: $name,
                factory: || {
                    ::std::sync::Arc::new(<$ty>::new()) as ::std::sync::Arc<dyn $crate::Block>
                },
            };
    };
}

/// Force-link a set of block crates so each crate's
/// `register_static_block!` entry survives the linker.
///
/// Takes a comma-separated list of **crate names** (underscored, e.g.
/// `wafer_block_cors`). Each name expands to `use ::<name> as _;`, which
/// pulls the crate's object file into the binary so its
/// `linkme::distributed_slice` registration entries are retained. The
/// consumer's `Cargo.toml` must declare each named crate as a dependency —
/// the macro generates use-statements, not Cargo entries.
///
/// The consumer supplies the block list; this macro is just the linking
/// machinery and works for any block crate (first- or third-party), not a
/// hardcoded battery roster.
///
/// # `WAFER_STATIC_BLOCKS`
///
/// Force-linking is only half the job, and on `wasm32` it does nothing at
/// all: `linkme` writes into a linker section that target does not have, so
/// an anchored crate's block never reaches
/// [`STATIC_BLOCK_REGISTRATIONS`](crate::static_registration::STATIC_BLOCK_REGISTRATIONS)
/// and the runtime comes up with an empty registry. Consumers used to paper
/// over that with a second, hand-maintained list of `register_block` calls
/// mirroring this one, with nothing keeping the two in step.
///
/// So the macro also emits, into the invoking module:
///
/// ```ignore
/// pub const WAFER_STATIC_BLOCKS: &[&wafer_block::StaticBlockRegistration];
/// ```
///
/// — the entries from the named crates that link-time collection cannot
/// reach **on this target**. It is empty wherever `linkme` works and holds
/// one entry per named crate on `wasm32`, so the call site needs no `cfg`:
///
/// ```ignore
/// wafer_block::use_static_blocks!(wafer_block_cors, wafer_block_security_headers);
/// // ...
/// wafer.register_static_blocks(WAFER_STATIC_BLOCKS)?;  // no-op off wasm32
/// ```
///
/// Every named crate must therefore invoke
/// [`register_static_block!`] — a crate anchored for some other reason has
/// no `__WAFER_STATIC_BLOCK` to point at and fails to compile on `wasm32`.
///
/// # Example
///
/// ```ignore
/// wafer_block::use_static_blocks!(wafer_block_cors, wafer_block_security_headers);
/// // expands to:
/// // use ::wafer_block_cors as _;
/// // use ::wafer_block_security_headers as _;
/// // pub const WAFER_STATIC_BLOCKS: &[&StaticBlockRegistration] = ...;
/// ```
#[macro_export]
macro_rules! use_static_blocks {
    ($($krate:ident),* $(,)?) => {
        $( use ::$krate as _; )*

        /// Static block registrations from the crates named in
        /// `use_static_blocks!` that link-time collection cannot reach on
        /// this target. Empty here — `linkme` collected them already.
        /// Pass it to `Wafer::register_static_blocks`.
        #[cfg(not(target_arch = "wasm32"))]
        pub const WAFER_STATIC_BLOCKS: &[&$crate::StaticBlockRegistration] = &[];

        /// Static block registrations from the crates named in
        /// `use_static_blocks!` that link-time collection cannot reach on
        /// this target. `wasm32` has no `linkme` section, so this is every
        /// named crate's block. Pass it to `Wafer::register_static_blocks`.
        #[cfg(target_arch = "wasm32")]
        pub const WAFER_STATIC_BLOCKS: &[&$crate::StaticBlockRegistration] =
            &[$( &::$krate::__WAFER_STATIC_BLOCK ),*];
    };
}
