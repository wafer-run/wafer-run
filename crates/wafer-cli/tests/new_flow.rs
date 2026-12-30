//! What `wafer new` creates builds and passes its own test, as it is.

use std::{fs, path::Path, process::Command};

use tempfile::tempdir;

/// Runs `wafer` in `cwd` and returns its output, failing with it on an error.
fn wafer(cwd: &Path, args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_wafer"))
        .current_dir(cwd)
        .args(args)
        // Kept between runs, so only the first one compiles the SDK.
        .env(
            "CARGO_TARGET_DIR",
            Path::new(env!("CARGO_TARGET_TMPDIR")).join("new_flow"),
        )
        // A coverage run instruments this test, not the block: wasm32 has no
        // profiler runtime to link.
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("RUSTC_WRAPPER")
        .env_remove("RUSTC_WORKSPACE_WRAPPER")
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "wafer {args:?} failed:\n{text}");
    text
}

/// Points the project's git dependencies at this checkout, so the test covers
/// the SDK and macro beside it, with the versions the fixture block locks.
fn use_this_checkout(project: &Path) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let root = root.canonicalize().unwrap();
    let manifest = project.join("Cargo.toml");
    let mut toml = fs::read_to_string(&manifest).unwrap();
    toml.push_str(&format!(
        "\n[patch.\"https://github.com/wafer-run/wafer-run.git\"]\n\
         wafer-sdk = {{ path = {:?} }}\n\
         wafer-block = {{ path = {:?} }}\n",
        root.join("sdks/rust"),
        root.join("crates/wafer-block"),
    ));
    fs::write(&manifest, toml).unwrap();
    fs::copy(
        root.join("crates/wafer-cli/tests/fixtures/macro_block/Cargo.lock"),
        project.join("Cargo.lock"),
    )
    .unwrap();
}

#[test]
fn a_new_block_builds_and_passes_its_test() {
    let tmp = tempdir().unwrap();
    // The last three are block names that cargo or Rust refuses as they are:
    // a leading digit, a keyword, and the name of one of its dependencies.
    for name in ["my-block", "2048", "self", "wafer-sdk"] {
        wafer(tmp.path(), &["new", &format!("acme/{name}")]);
        let project = tmp.path().join(name);
        use_this_checkout(&project);

        let built = wafer(&project, &["build"]);
        assert!(
            built.contains(&format!("OK  acme/{name} v0.1.0")),
            "{built}"
        );

        let tested = wafer(&project, &["test"]);
        assert!(tested.contains("PASS  echo.json"), "{tested}");
    }
}
