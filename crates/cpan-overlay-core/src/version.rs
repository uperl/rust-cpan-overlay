//! Perl version comparison, following the `version.pm` model.
//!
//! * Decimal versions (`1.24`, `0.001_002`) split the fraction into groups
//!   of three digits: `1.24` is `1.240`, i.e. `v1.240.0`.
//! * Dotted versions (`v1.2.3`, or any version with two or more dots) are
//!   compared component-wise.
//! * Underscores (developer releases) are ignored for ordering.
//!
//! Anything else (including `undef`) is not comparable and yields `None`;
//! callers must decide explicitly what that means.

use std::cmp::Ordering;

/// Normalise a version to its numeric components.
pub fn parse(raw: &str) -> Option<Vec<u64>> {
    let s = raw.trim();
    if s.is_empty() || s == "undef" {
        return None;
    }
    let dotted = s.starts_with('v') || s.matches('.').count() >= 2;
    let mut s = s.strip_prefix('v').unwrap_or(s).replace('_', "");
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return None;
    }
    if dotted {
        // Perl reads `.1.2` as `0.1.2`, but doesn't accept `v.1.2`.
        if s.starts_with('.') && !raw.trim().starts_with('v') {
            s.insert(0, '0');
        }
        s.split('.').map(|c| c.parse().ok()).collect()
    } else {
        let (int, frac) = s.split_once('.').unwrap_or((&s, ""));
        if int.is_empty() && frac.is_empty() {
            return None;
        }
        let mut out = vec![if int.is_empty() { 0 } else { int.parse().ok()? }];
        let mut frac = frac.to_string();
        while frac.len() % 3 != 0 {
            frac.push('0');
        }
        for chunk in frac.as_bytes().chunks(3) {
            out.push(std::str::from_utf8(chunk).ok()?.parse().ok()?);
        }
        Some(out)
    }
}

/// Compare two Perl versions; `None` when either is not comparable.
pub fn compare(a: &str, b: &str) -> Option<Ordering> {
    let (a, b) = (parse(a)?, parse(b)?);
    let n = a.len().max(b.len());
    Some(
        (0..n)
            .map(|i| {
                a.get(i)
                    .copied()
                    .unwrap_or(0)
                    .cmp(&b.get(i).copied().unwrap_or(0))
            })
            .find(|o| o.is_ne())
            .unwrap_or(Ordering::Equal),
    )
}

/// A version that can always be compared, as MetaCPAN does: what follows the numbers,
/// such as `-TRIAL`, doesn't count, and what isn't a version is 0.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version(Vec<u64>);

impl Version {
    pub fn new(raw: Option<&str>) -> Self {
        let raw = raw.unwrap_or_default().trim();
        let (v, rest) = match raw.strip_prefix(['v', 'V']) {
            Some(rest) => ("v", rest),
            None => ("", raw),
        };
        let end = rest.find(|c: char| !c.is_ascii_digit() && c != '.' && c != '_');
        let number = format!("{v}{}", &rest[..end.unwrap_or(rest.len())]);
        let mut parts = parse(&number).unwrap_or_default();
        // Then the order is that of the lists: `1.1` is `1.100`, and less than `1.100_001`.
        while parts.last() == Some(&0) {
            parts.pop();
        }
        Version(parts)
    }

    /// As a decimal number, like `numify` in `version.pm`.
    pub fn numify(&self) -> String {
        let mut parts = self.0.iter();
        let mut n = format!("{}.", parts.next().unwrap_or(&0));
        for part in parts {
            n.push_str(&format!("{part:03}"));
        }
        if n.ends_with('.') {
            n.push_str("000");
        }
        n
    }
}

/// Whether a release with this version is a developer release.
pub fn is_developer(release: &str) -> bool {
    release.contains('_') || release.contains("-TRIAL")
}

#[cfg(test)]
mod tests {
    use super::*;
    use Ordering::*;

    #[test]
    fn decimal() {
        assert_eq!(parse("1.24"), Some(vec![1, 240]));
        assert_eq!(compare("1.24", "1.3"), Some(Less));
        assert_eq!(compare("1.10", "1.1"), Some(Equal));
        assert_eq!(compare("1.27", "1.27"), Some(Equal));
        assert_eq!(compare("0.001002", "0.001_002"), Some(Equal));
        assert_eq!(compare("2", "1.999"), Some(Greater));
    }

    #[test]
    fn dotted() {
        // version.pm: 1.24 is v1.240.0, so 1.24.1 is *older* than 1.24.
        assert_eq!(compare("1.24.1", "1.24"), Some(Less));
        assert_eq!(compare("1.240.1", "1.24"), Some(Greater));
        assert_eq!(compare("v1.2.3", "1.2.3"), Some(Equal));
        assert_eq!(compare("v1.2", "1.002"), Some(Equal));
        assert_eq!(compare("1.24_01", "1.24"), Some(Greater));
        assert_eq!(compare("1.2.10", "1.2.9"), Some(Greater));
        assert_eq!(compare(".1.2", "0.001002"), Some(Equal));
        assert_eq!(compare(".1.2.3", "0.001002003"), Some(Equal));
        assert_eq!(compare(".1.2_3", "v0.1.23"), Some(Equal));
        assert_eq!(compare(".1.2", ".1"), Some(Less));
    }

    #[test]
    fn always_comparable() {
        let v = |raw| Version::new(Some(raw));
        for (a, b, want) in [
            ("1.24", "1.3", Less),
            ("1.10", "1.1", Equal),
            ("1", "v1.0.0", Equal),
            ("1.24.1", "1.24", Less),
            ("1.1_01", "1.1", Greater),
            ("1.0-TRIAL", "1.0", Equal),
            ("1.2-TRIAL3", "1.1", Greater),
            ("V1.2.3", "1.2.3", Equal),
            ("undef", "0", Equal),
            ("version", "0", Equal),
            ("", "0.0", Equal),
            ("0.001", "0", Greater),
            (".1.2", "0", Greater),
            (".1.2", "0.1.2", Equal),
        ] {
            assert_eq!(v(a).cmp(&v(b)), want, "{a} {b}");
        }
        assert_eq!(Version::new(None), v("0"));
        for (release, want) in [("1.0", false), ("1.0_1", true), ("1.0-TRIAL2", true)] {
            assert_eq!(is_developer(release), want);
        }
    }

    #[test]
    fn numbers() {
        for (version, want) in [
            ("1.24", "1.240"),
            ("0.0001", "0.000100"),
            ("v1.2.3", "1.002003"),
            (".1.2", "0.001002"),
            ("1.1_01", "1.101"),
            ("5.044000", "5.044"),
            ("2", "2.000"),
            ("undef", "0.000"),
        ] {
            assert_eq!(Version::new(Some(version)).numify(), want, "{version}");
        }
    }

    #[test]
    fn incomparable() {
        assert_eq!(compare("undef", "1.0"), None);
        assert_eq!(compare("1.0-TRIAL", "1.0"), None);
        assert_eq!(compare("", "1.0"), None);
        for invalid in [".", "..", "..1", "v.1.2", "1..2", "1.2."] {
            assert_eq!(compare(invalid, "1.0"), None, "{invalid}");
        }
    }
}
