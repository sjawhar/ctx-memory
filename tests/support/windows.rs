//! The windows a fetch published, as a test reads them from its data directory.

#![allow(dead_code)]

use std::path::{Path, PathBuf};

use anyhow::{bail, Context as _, Result};

/// The manifest of the one window a fetch published under `data`, the data directory, as its
/// file holds it. A test whose fetch publishes one window reads its evidence here, so a run
/// that published another, or none, fails the test rather than leaving it to pick.
///
/// # Errors
///
/// Returns an error when the windows cannot be listed, when they are not one, or when the
/// manifest cannot be read.
pub fn published_manifest(data: &Path) -> Result<String> {
    let manifests = published_manifests(data)?;
    let [manifest] = manifests.as_slice() else {
        bail!(
            "{} holds {} published window(s), not one",
            data.display(),
            manifests.len()
        );
    };
    std::fs::read_to_string(manifest).with_context(|| format!("reading {}", manifest.display()))
}

/// The manifest file of each window a fetch published under `data`, oldest first.
///
/// # Errors
///
/// Returns an error when the windows cannot be listed.
pub fn published_manifests(data: &Path) -> Result<Vec<PathBuf>> {
    let windows = data.join("windows");
    let mut manifests = Vec::new();
    for entry in
        std::fs::read_dir(&windows).with_context(|| format!("listing {}", windows.display()))?
    {
        let manifest = entry?.path().join("manifest.json");
        if manifest.is_file() {
            manifests.push(manifest);
        }
    }
    manifests.sort();
    Ok(manifests)
}
