//! scripts/rust-version: the version rust-toolchain.toml names, and the CI check that no workflow
//! names another. Each test runs a copy of the script in a scratch tree of its own, so the check
//! reads only the files the test writes.

mod support;

use std::collections::BTreeSet;
use std::path::Path;
use std::process::{Command, Output};

use anyhow::{Context as _, Result};

/// A scratch tree with a copy of the script, a toolchain file whose channel line is `channel`, and
/// `files`, each a path under `.github/` and its text.
fn tree(label: &str, channel: &str, files: &[(&str, &str)]) -> Result<support::ScratchDir> {
    let root = support::scratch(label)?;
    std::fs::create_dir_all(root.join("scripts"))?;
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/rust-version"),
        root.join("scripts/rust-version"),
    )
    .context("copying scripts/rust-version")?;
    std::fs::write(
        root.join("rust-toolchain.toml"),
        format!("[toolchain]\n{channel}\ncomponents = [\"rustfmt\", \"clippy\"]\n"),
    )?;
    for (path, text) in files {
        let path = root.join(".github").join(path);
        std::fs::create_dir_all(path.parent().context("a file under .github has a parent")?)?;
        std::fs::write(path, text)?;
    }
    Ok(root)
}

/// The script, run by bash rather than executed: a copy this process just wrote could still be
/// open for writing in a child another test thread forked, and exec would fail on it.
fn rust_version(root: &Path, args: &[&str]) -> Result<Output> {
    Command::new("bash")
        .arg(root.join("scripts/rust-version"))
        .args(args)
        .output()
        .context("running scripts/rust-version")
}

/// The line numbers the check reported in `path`, a path under `.github/`.
fn reported(stderr: &str, path: &str) -> Result<BTreeSet<usize>> {
    let prefix = format!(".github/{path}:");
    stderr
        .lines()
        .filter_map(|line| line.strip_prefix(&prefix))
        .map(|rest| {
            let number = rest.split(':').next().unwrap_or_default();
            number
                .parse()
                .with_context(|| format!("no line number in {rest:?}"))
        })
        .collect()
}

const PINNED: &str = "channel = \"1.99.1\"";

/// The lines the check must report in [`PLANTED`]: every form it reads as naming a toolchain,
/// each naming one other than 1.99.1. The other lines, the quiet job's among them, name none, or
/// 1.99.1 itself.
const NAMING: [usize; 38] = [
    4, 5, 6, 10, 13, 15, 16, 17, 19, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 38,
    41, 42, 43, 44, 45, 48, 49, 52, 55, 57, 59, 61, 63, 64,
];

const PLANTED: &str = r#"name: planted
on: { pull_request: {} }
env:
  RUST_VERSION: "1.100.1"
  RUSTUP_TOOLCHAIN: nightly-2026-11-08
  RUST_TOOLCHAIN: beta
jobs:
  named:
    runs-on: ubuntu-latest
    container: rust:1.100.1-alpine3.24
    strategy:
      matrix:
        toolchain: [stable, "1.98.0"]
        version:
          - nightly
          - 1.97.1
        os: [nightly, 1.96.0]
        include:
          - version: beta
            os: ubuntu-24.04
    steps:
      - uses: dtolnay/rust-toolchain@b725eda525362e7cf34af9a7243cac1e3f01a7ec
      - uses: "actions-rust-lang/setup-rust-toolchain@v1"
      - uses: moonrepo/setup-rust@v1
        with: { channel: stable }
      - run: cargo +nightly fmt --check
      - run: rustup default beta; cargo build
      - run: rustup toolchain install --profile minimal 1.99
      - run: curl -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain 1.100.0
      - run: docker run --rm docker.io/library/rust:latest rustc --version
      - run: docker run --rm -v "$PWD:/src" rust cargo build
      - run: echo "RUSTUP_TOOLCHAIN=nightly" >> "$GITHUB_ENV"
      - run: mise use -g rust@1.98.0
      - run: ~/.rustup/toolchains/nightly-x86_64-unknown-linux-gnu/bin/cargo build
      - run: curl -O https://static.rust-lang.org/dist/rust-1.98.0-x86_64-unknown-linux-gnu.tar.gz
      - run: |
          docker run --rm -v "$PWD:/src" \
            rust:alpine cargo build
      - run: |
          docker run --rm \
            rust cargo build
      - run: docker run --rm rust@sha256:0000000000000000000000000000000000000000000000000000000000000000 cargo build
      - run: rustup default "$TC"
      - run: rustup default "${{ inputs.rust }}"
      - run: cargo "+${{ inputs.toolchain }}" build
      - run: |
          rustup toolchain install --profile minimal \
            1.98.0
      - uses: houseabsolute/actions-rust-cross@v1
  floating:
    runs-on: ubuntu-latest
    container: rust:1-alpine3.24
    services:
      cache:
        image: docker.io/library/rust
      pinned:
        image: rust@sha256:1111111111111111111111111111111111111111111111111111111111111111
    steps:
      # Built with rust 1.98.
  musl:
    container: clux/muslrust:stable
    steps:
      - run: docker run --rm -v "$PWD:/src" messense/rust-musl-cross:x86_64-musl cargo build
      - uses: actions-rs/toolchain@v1
  quiet:
    runs-on: ubuntu-24.04
    container: rust:1.99.1-alpine3.24
    env:
      RUST_VERSION: ${{ needs.version.outputs.rust }}
      go-version: '1.22'
      version: 1.5.0
      environment: stable
      branches: [main, nightly]
      tags: [beta, stable]
      options:
        - stable
        - beta
    if: contains(github.ref, 'nightly') || format('{0}-{1}', github.sha, 'beta') != ''
    strategy:
      matrix:
        os: [ubuntu-24.04, macos-15]
    steps:
      # Keep the cache small, stable and quick; terraform 1.5, 1.6 work, and we trust 1.2.
      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1
      - uses: Swatinem/rust-cache@2201cc584a476d1b508be977bbe4b7d1c7a52e9c # v2.9.3
        with: { prefix-key: "rust:v1", key: "rust:linux-${{ hashFiles('Cargo.lock') }}" }
      - run: rustup toolchain install --no-self-update && rustup target add "$TARGET"
      - run: echo "the image has $image, but the file names $RUST_VERSION" >&2
      - run: |
          docker run -e RUSTUP_TOOLCHAIN="$RUST_VERSION" -e TARGET \
            "$RUST_ALPINE" sh -euc 'cargo build'
      - run: rustup toolchain install 1.99.1
      - run: pip install numpy==1.26.4 && cargo test
      - run: echo "Released to beta, 1.4.0"
      - name: ctx, nightly
      - run: uv tool install ruff==0.9.1
      - uses: taiki-e/install-action@v2
        with: { tool: "cargo-hack@0.6.33,just@1.36.0" }
      - uses: example/trusted-publish-action@v1
"#;

#[test]
fn each_form_of_another_toolchain_fails_the_check_on_its_own_line() -> Result<()> {
    let root = tree(
        "rust-version-planted",
        PINNED,
        &[("workflows/planted.yml", PLANTED)],
    )?;
    let output = rust_version(&root, &["check"]);
    support::remove_scratch(&root)?;
    let output = output?;
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert_eq!(
        reported(&stderr, "workflows/planted.yml")?,
        BTreeSet::from(NAMING),
        "{stderr}"
    );
    for message in [
        "planted.yml:13: names Rust stable, but rust-toolchain.toml names 1.99.1",
        "planted.yml:13: names Rust 1.98.0, but rust-toolchain.toml names 1.99.1",
        "planted.yml:17: names Rust nightly,",
        "planted.yml:17: names Rust 1.96.0,",
        "planted.yml:19: names Rust beta,",
        "planted.yml:22: dtolnay/rust-toolchain installs Rust",
        "planted.yml:24: moonrepo/setup-rust installs Rust",
        "planted.yml:27: names Rust beta,",
        "planted.yml:30: names Rust rust:latest,",
        "planted.yml:31: names Rust rust with no tag",
        "planted.yml:32: names Rust nightly,",
        "planted.yml:35: names Rust 1.98.0-x86_64",
        "planted.yml:38: names Rust rust:alpine,",
        "planted.yml:41: names Rust rust with no tag",
        "planted.yml:42: pins a rust image by digest",
        "planted.yml:43: gives cargo or rustup a toolchain from a variable",
        "planted.yml:44: gives cargo or rustup a toolchain from a variable",
        "planted.yml:45: gives cargo or rustup a toolchain from a variable",
        "planted.yml:48: names Rust 1.98.0,",
        "planted.yml:49: houseabsolute/actions-rust-cross installs Rust",
        "planted.yml:52: names Rust rust:1-alpine3.24,",
        "planted.yml:57: pins a rust image by digest",
        "planted.yml:59: names Rust 1.98,",
        "planted.yml:61: uses the clux/muslrust:stable image, which brings a Rust of its own",
        "planted.yml:63: uses the messense/rust-musl-cross:x86_64-musl image",
        "planted.yml:64: actions-rs/toolchain installs Rust",
    ] {
        assert!(stderr.contains(message), "no {message:?} in:\n{stderr}");
    }
    Ok(())
}

#[test]
fn files_that_name_only_the_files_version_pass() -> Result<()> {
    let quiet = PLANTED
        .lines()
        .skip_while(|line| !line.starts_with("  quiet:"))
        .collect::<Vec<_>>()
        .join("\n");
    let workflow = format!(
        "name: quiet\non: {{ pull_request: {{}} }}\njobs:\n{quiet}\n      # rust:1.99.1-alpine3.24\n"
    );
    let none = "name: none\non: push\njobs:\n  build:\n    runs-on: ubuntu-24.04\n    steps:\n      - run: make\n";
    // The one rust image a workflow may pin by digest: release.yml's RUST_ALPINE.
    let release = "name: release\nenv:\n  RUST_ALPINE: rust@sha256:b1d5dd5a22a09404d3e798c0cf051b689077360374eb505fa5bb93c479693d87\n";
    let root = tree(
        "rust-version-quiet",
        PINNED,
        &[
            ("workflows/quiet.yml", &workflow),
            ("workflows/none.yml", none),
            ("workflows/release.yml", release),
        ],
    )?;
    let output = rust_version(&root, &["check"]);
    support::remove_scratch(&root)?;
    let output = output?;
    let stdout = String::from_utf8_lossy(&output.stdout);

    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        stdout.contains("the 3 files read,")
            && stdout
                .contains("name no Rust toolchain but rust-toolchain.toml's 1.99.1 (3 mentions)"),
        "{stdout}"
    );
    Ok(())
}

#[test]
fn a_composite_action_is_checked_like_a_workflow() -> Result<()> {
    let action = "name: setup\nruns:\n  using: composite\n  steps:\n    - run: rustup default nightly\n      shell: bash\n";
    let root = tree(
        "rust-version-action",
        PINNED,
        &[("actions/setup/action.yml", action)],
    )?;
    let output = rust_version(&root, &["check"]);
    support::remove_scratch(&root)?;
    let output = output?;
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert_eq!(
        reported(&stderr, "actions/setup/action.yml")?,
        BTreeSet::from([5]),
        "{stderr}"
    );
    Ok(())
}

#[test]
fn the_version_is_the_files_and_a_channel_there_is_refused() -> Result<()> {
    let root = tree("rust-version-print", PINNED, &[])?;
    let double = rust_version(&root, &[]);
    std::fs::write(
        root.join("rust-toolchain.toml"),
        "[toolchain]\nchannel = '1.99.1'\n",
    )?;
    let single = rust_version(&root, &[]);
    std::fs::write(
        root.join("rust-toolchain.toml"),
        "[toolchain]\nchannel = \"stable\"\n",
    )?;
    let channel = rust_version(&root, &[]);
    support::remove_scratch(&root)?;
    let (double, single, channel) = (double?, single?, channel?);

    assert_eq!(String::from_utf8_lossy(&double.stdout), "1.99.1\n");
    assert_eq!(String::from_utf8_lossy(&single.stdout), "1.99.1\n");
    assert_eq!(channel.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&channel.stderr)
            .contains("rust-toolchain.toml must name one Rust release"),
        "{}",
        String::from_utf8_lossy(&channel.stderr)
    );
    Ok(())
}

#[test]
fn a_check_that_found_no_workflow_fails() -> Result<()> {
    let root = tree("rust-version-empty", PINNED, &[])?;
    let output = rust_version(&root, &["check"]);
    support::remove_scratch(&root)?;
    let output = output?;

    assert_eq!(output.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("found no workflow to check"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}
