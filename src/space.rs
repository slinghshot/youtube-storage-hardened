//! Free-space checks, so a large job fails before the slow work instead of after it.

use crate::Result;
use std::{io, path::Path};

/// Bytes available to this user on the filesystem that holds `path`.
pub fn available(path: &Path) -> io::Result<u64> {
    let stats = rustix::fs::statvfs(path)?;
    Ok(stats.f_bavail.saturating_mul(stats.f_frsize))
}

/// Fail early if the filesystem holding `path` has less than `needed` bytes free.
/// If the space can't be measured, the job goes ahead and the OS reports any shortage.
pub fn require(path: &Path, needed: u64, purpose: &str) -> Result<()> {
    match available(path) {
        Ok(free) if free < needed => Err(format!(
            "Not enough free space for {purpose} in {path:?}: about {} needed, {} free.",
            human(needed),
            human(free)
        )
        .into()),
        _ => Ok(()),
    }
}

pub fn human(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["bytes", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1000.0 && unit < UNITS.len() - 1 {
        value /= 1000.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} bytes")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn measures_and_refuses() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let free = available(dir.path())?;
        assert!(free > 0);
        require(dir.path(), 1, "a test")?;
        let error = require(dir.path(), u64::MAX, "a test")
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("Not enough free space for a test"),
            "{error}"
        );
        Ok(())
    }

    #[test]
    fn formats_sizes() {
        assert_eq!(human(999), "999 bytes");
        assert_eq!(human(1_500_000), "1.5 MB");
        assert_eq!(human(17_500_000_000), "17.5 GB");
    }
}
