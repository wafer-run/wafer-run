use std::path::Path;

use anyhow::{bail, Context};

use crate::block_name::parse_org_block;

/// Create a new Rust block project directory for the given `name`.
///
/// `name` must be in `{org}/{block}` format. The directory created is named
/// after the block segment (the part after "/").
pub fn scaffold(name: &str) -> anyhow::Result<()> {
    // Validate name format.
    let (org, block_name) = parse_org_block(name)?;
    let block_name = block_name.as_str();
    let dir = Path::new(block_name);

    if dir.exists() {
        bail!("Directory {dir:?} already exists");
    }

    std::fs::create_dir_all(dir)
        .with_context(|| format!("Failed to create directory {}", dir.display()))?;

    // Write wafer.toml — the single source of package metadata for
    // build/package/publish/install.
    write_wafer_toml(dir, &org, block_name)?;

    // Write the sample test.
    write_test_fixture(dir)?;

    scaffold_rust(dir, name, block_name)?;

    println!("Created block project in ./{block_name}/");
    println!("  wafer.toml");
    println!("  Cargo.toml");
    println!("  src/lib.rs");
    println!("  tests/echo.json");
    println!("  tests/echo.expected.json");

    Ok(())
}

// ---------------------------------------------------------------------------
// Rust scaffold
// ---------------------------------------------------------------------------

fn scaffold_rust(dir: &Path, full_name: &str, block_name: &str) -> anyhow::Result<()> {
    // Standalone workspace + cdylib Cargo.toml.
    let cargo_toml = format!(
        r#"[workspace]
resolver = "2"
members = ["."]

[package]
name = "{block_name}"
version = "0.1.0"
edition = "2021"

[lib]
crate-type = ["cdylib", "rlib"]

[dependencies]
wafer-sdk = {{ git = "https://github.com/wafer-run/wafer-run.git", package = "wafer-sdk" }}
wafer-block = {{ git = "https://github.com/wafer-run/wafer-run.git", package = "wafer-block" }}
"#
    );
    write_file(dir, "Cargo.toml", &cargo_toml)?;

    // src/lib.rs skeleton.
    let src_dir = dir.join("src");
    std::fs::create_dir_all(&src_dir)
        .with_context(|| format!("Failed to create {}", src_dir.display()))?;

    let lib_rs = format!(
        r#"use wafer_sdk::*;

struct {struct_name};

#[wafer_block(
    name = "{full_name}",
    version = "0.1.0",
    interface = "handler@v1",
    summary = "A WAFER block: {full_name}"
)]
impl {struct_name} {{
    fn handle(_msg: Message, body: Vec<u8>) -> GuestResult {{
        GuestResult::respond(body)
    }}
}}
"#,
        struct_name = to_struct_name(block_name),
        full_name = full_name
    );
    write_file(&src_dir, "lib.rs", &lib_rs)?;

    Ok(())
}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

/// Write the `wafer.toml` template: `[package]` identity plus a one-line
/// summary. ABI is pinned at 1 (the only ABI major the runtime speaks).
fn write_wafer_toml(dir: &Path, org: &str, block_name: &str) -> anyhow::Result<()> {
    let body = format!(
        r#"[package]
org = "{org}"
name = "{block_name}"
version = "0.1.0"
abi = 1
summary = "A WAFER block: {org}/{block_name}"
"#
    );
    write_file(dir, "wafer.toml", &body)
}

/// Write one test for the block [`scaffold_rust`] writes: the body it is sent
/// (`tests/echo.json`) and the result it must give (`tests/echo.expected.json`).
/// `wafer test` reads both; a body is an array of its bytes.
fn write_test_fixture(dir: &Path) -> anyhow::Result<()> {
    let tests_dir = dir.join("tests");
    std::fs::create_dir_all(&tests_dir)
        .with_context(|| format!("Failed to create {}", tests_dir.display()))?;

    let body = b"hello";
    let request = serde_json::json!({ "kind": "run", "data": body, "meta": [] });
    let expected = serde_json::json!({
        "action": "Respond",
        "response": { "data": body, "meta": [] },
        "error": null,
        "message": null,
    });
    for (name, value) in [("echo.json", request), ("echo.expected.json", expected)] {
        let json = serde_json::to_string_pretty(&value)
            .with_context(|| format!("Failed to serialize {name}"))?;
        write_file(&tests_dir, name, &(json + "\n"))?;
    }

    Ok(())
}

fn write_file(dir: &Path, name: &str, content: &str) -> anyhow::Result<()> {
    let path = dir.join(name);
    std::fs::write(&path, content).with_context(|| format!("Failed to write {}", path.display()))
}

/// Convert a kebab-case block name to PascalCase for a Rust struct.
///
/// Examples: "my-block" → "MyBlock", "auth" → "Auth"
fn to_struct_name(s: &str) -> String {
    s.split('-')
        .map(|part| {
            let mut chars = part.chars();
            chars.next().map_or_else(String::new, |first| {
                first.to_uppercase().collect::<String>() + chars.as_str()
            })
        })
        .collect()
}
