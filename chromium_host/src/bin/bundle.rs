//! Assembles `cheetah-chromium-host.app`: the host, CEF's framework and the helper apps CEF
//! starts its child processes from.
//!
//! Usage: bundle-chromium-host <directory with the built executables> <output directory>

use std::path::PathBuf;

use anyhow::{Context as _, Result};
use cef::build_util::mac::{BundleInfo, bundle};
use semver::Version;

fn main() -> Result<()> {
    let mut arguments = std::env::args_os().skip(1);
    let built = PathBuf::from(arguments.next().context("missing the build directory")?);
    let output = PathBuf::from(arguments.next().context("missing the output directory")?);
    std::fs::create_dir_all(&output)?;
    let info = BundleInfo::new(
        "cheetah-chromium-host",
        "io.github.achillis4.cheetah-chromium-host",
        "Cheetah Chromium Host",
        "English",
        Version::new(0, 1, 0),
    );
    let app = bundle(
        &output,
        &built,
        "cheetah-chromium-host",
        "cheetah-chromium-host-helper",
        None,
        info,
    )?;
    println!("{}", app.display());
    Ok(())
}
