//! A block registered with `register_static_block!` is in
//! `STATIC_BLOCK_REGISTRATIONS` of every native program that links its crate.
//!
//! No code refers to such an entry, so the linker decides whether it stays,
//! and that differs by toolchain and by profile. The workspace's tests run
//! this file as a debug build on the machine they are on;
//! `scripts/check.sh windows` runs it with both Windows toolchains, as a debug
//! build and with the release profile.

use wafer_block::{
    wafer_async_trait, Block, BlockInfo, Context, InputStream, Message, OutputStream,
    STATIC_BLOCK_REGISTRATIONS,
};
// Linked for its block and not used otherwise, as a program names a block crate.
use wafer_block_readonly_guard as _;

/// A block without a use. `N` tells two of them apart.
struct Idle<const N: u8>;

impl<const N: u8> Idle<N> {
    fn new() -> Self {
        Self
    }
}

#[wafer_async_trait]
impl<const N: u8> Block for Idle<N> {
    fn info(&self) -> BlockInfo {
        BlockInfo::new(
            format!("test/idle-{N}"),
            "0.0.1",
            "http-handler@v1",
            "Drops every request",
        )
    }

    async fn handle(&self, _ctx: &dyn Context, _msg: Message, _input: InputStream) -> OutputStream {
        OutputStream::drop_request()
    }
}

wafer_block::register_static_block!("test/idle-1", Idle<1>);
wafer_block::register_static_block!("test/idle-2", Idle<2>);

#[test]
fn every_linked_block_is_registered() {
    let mut registered: Vec<(&str, String)> = STATIC_BLOCK_REGISTRATIONS
        .iter()
        .map(|entry| (entry.name, (entry.factory)().info().name))
        .collect();
    registered.sort();

    let expected = ["test/idle-1", "test/idle-2", "wafer-run/readonly-guard"]
        .map(|name| (name, name.to_string()));
    assert_eq!(
        registered, expected,
        "(registered name, name of the block it builds)"
    );
}
