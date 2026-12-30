use std::path::Path;

use anyhow::bail;

/// The programming language of a block project.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    Rust,
    Go,
}

/// Detect the language of an existing block project in `dir` by inspecting
/// well-known files.
///
/// Detection order:
///   1. `Cargo.toml`  → Rust
///   2. `go.mod`      → Go
pub fn detect_language(dir: &Path) -> anyhow::Result<Lang> {
    if dir.join("Cargo.toml").exists() {
        return Ok(Lang::Rust);
    }
    if dir.join("go.mod").exists() {
        return Ok(Lang::Go);
    }
    bail!(
        "Could not detect language in {}: no Cargo.toml or go.mod found",
        dir.display()
    )
}
