//! Deterministic structural merges of independent insertions.
//!
//! Drivers can approve a byte-preserving candidate or decline it. Callers
//! fall back to their text conflict when no driver accepts the candidate.

#[cfg(feature = "rust")]
mod rust;

/// Two insertions at one byte offset, in canonical byte order.
pub struct Insertion<'a> {
    /// Original file.
    pub base: &'a str,
    /// Byte offset of the insertion in the base.
    pub gap: usize,
    /// Complete proposed file.
    pub merged: &'a str,
    /// Verbatim inserted text from each side.
    pub additions: [&'a str; 2],
}

/// A deterministic, bounded validator for one kind of file.
pub trait Driver: Sync {
    /// Returns the case-sensitive extension this driver handles.
    fn extension(&self) -> &'static str;

    /// Returns `Some(())` only if both additions can coexist in this context.
    fn validate(&self, insertion: &Insertion<'_>) -> Option<()>;
}

/// Drivers compiled into this build, in dispatch order.
pub const DRIVERS: &[&dyn Driver] = &[
    #[cfg(feature = "rust")]
    &rust::Rust,
];

/// Combines two pure insertions before the same one-based line of `base`.
/// Returns `None` on an unsupported path, invalid input or uncertain merge.
#[must_use]
pub fn reconcile(path: &str, base: &[u8], sides: [&[u8]; 2], line: usize) -> Option<Vec<u8>> {
    let extension = path.rsplit_once('.')?.1;
    let driver = DRIVERS.iter().find(|d| d.extension() == extension)?;
    if sides
        .iter()
        .any(|side| side.len() > 512 * 1024 || side.len() <= base.len())
    {
        return None;
    }
    let base = str::from_utf8(base).ok()?;
    let gap = if line == 1 {
        0
    } else {
        base.match_indices('\n').nth(line.checked_sub(2)?)?.0 + 1
    };
    let (prefix, suffix) = base.split_at(gap);
    let insertion = |side| {
        str::from_utf8(side)
            .ok()?
            .strip_prefix(prefix)?
            .strip_suffix(suffix)
    };
    let mut additions = [insertion(sides[0])?, insertion(sides[1])?];
    additions.sort_unstable();
    let merged = [prefix, additions[0], additions[1], suffix].concat();
    driver.validate(&Insertion {
        base,
        gap,
        merged: &merged,
        additions,
    })?;
    Some(merged.into_bytes())
}
