//! Build stamps let `aida --version` show "0.4.0 (built 2026-05-03T01:23:45Z, sha abc1234)".
//! Lets `aida upgrade` distinguish two binaries at the same version number.

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // ---- Build-time stamps (EPIC-1-001) -------------------------------------

    // Unix epoch seconds at build time. Formatted at runtime to keep the
    // build-script deps minimal (no chrono in build.rs).
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    println!("cargo:rustc-env=AIDA_BUILD_UNIX_TIME={}", now_secs);

    // Git SHA, dirty flag and their rerun triggers.
    emit_git_stamps();

    Ok(())
}

include!("build_git_stamp.rs");
