//! Version checks for the programs gunt drives.

use rootcause::bail;

/// A program's major and minor version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Version(pub(crate) u32, pub(crate) u32);

impl Version {
    /// Reads `<prefix>X.Y` from the first line of a program's version output; whatever follows the minor
    /// number (patch, `-dev`, a vendor suffix) is ignored.
    pub(crate) fn parse(output: &[u8], prefix: &str) -> rootcause::Result<Self> {
        let line = std::str::from_utf8(output)?
            .lines()
            .next()
            .unwrap_or_default();
        let Some(number) = line.strip_prefix(prefix) else {
            bail!("unrecognised version output: {line}");
        };
        let mut parts = number.split([' ', '.', '-', '+']);
        let mut next = || parts.next().unwrap_or_default().parse::<u32>();
        Ok(Self(next()?, next()?))
    }

    /// Fails, naming `program`, when this is older than `minimum`.
    pub(crate) fn require(self, program: &str, minimum: Self) -> rootcause::Result<()> {
        if self < minimum {
            bail!(
                "gunt needs {program} {}.{} or newer, found {}.{}",
                minimum.0,
                minimum.1,
                self.0,
                self.1
            );
        }
        Ok(())
    }
}
