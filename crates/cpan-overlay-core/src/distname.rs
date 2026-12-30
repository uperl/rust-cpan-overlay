//! Split CPAN archive file names into distribution name and version.
//!
//! This is a deliberately conservative subset of `CPAN::DistnameInfo`: it
//! handles the conventional `Name-Version.ext` layout and returns `None`
//! for anything else rather than guessing.

const EXTENSIONS: &[&str] = &[".tar.gz", ".tgz", ".tar.bz2", ".tar.xz", ".tar", ".zip"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DistInfo<'a> {
    pub name: &'a str,
    pub version: &'a str,
}

/// Parse a file name (or a full `A/AU/AUTHOR/...` path; only the last
/// component is used).
///
/// `Foo-0.6-1` is read as Foo 0.6-1. When the distribution name is already
/// known, use [`parse_as`], which also accepts `Foo-0.6` 1.
pub fn parse(path: &str) -> Option<DistInfo<'_>> {
    readings(path).last()
}

/// Parse `path` as a release of the distribution `name`, if it can be one.
pub fn parse_as<'a>(path: &'a str, name: &str) -> Option<DistInfo<'a>> {
    readings(path).find(|i| i.name == name)
}

/// Every plausible reading of a file name. The first splits at the last
/// possible place; when that leaves an integer after a dotted version
/// (`Foo-0.6-1`), a second takes both as the version, and is the likelier.
/// Dots are legal in distribution names, so neither can be ruled out.
pub fn readings(path: &str) -> impl Iterator<Item = DistInfo<'_>> {
    let literal = split_last(path);
    let joined = literal.as_ref().and_then(|i| {
        let (name, dotted) = i.name.rsplit_once('-')?;
        let suffixed = i.version.bytes().all(|b| b.is_ascii_digit());
        (suffixed && !name.is_empty() && is_dotted_version(dotted)).then(|| {
            // Both parts are slices of the same stem, one '-' apart.
            let stem_len = i.name.len() + 1 + i.version.len();
            let file = path.rsplit('/').next().unwrap_or(path);
            DistInfo {
                name,
                version: &file[name.len() + 1..stem_len],
            }
        })
    });
    literal.into_iter().chain(joined)
}

/// `path` without the extension of an archive, if it has one.
pub(crate) fn stem(path: &str) -> Option<&str> {
    EXTENSIONS.iter().find_map(|ext| {
        path.len()
            .checked_sub(ext.len())
            .filter(|&n| path[n..].eq_ignore_ascii_case(ext))
            .map(|n| &path[..n])
    })
}

fn split_last(path: &str) -> Option<DistInfo<'_>> {
    let file = path.rsplit('/').next()?;
    let stem = stem(file)?;
    // The version starts after the last '-' that is followed by a digit or
    // by 'v' and a digit.
    let bytes = stem.as_bytes();
    let split = (0..bytes.len()).rev().find(|&i| {
        bytes[i] == b'-'
            && match bytes.get(i + 1) {
                Some(b) if b.is_ascii_digit() => true,
                Some(b'v') => bytes.get(i + 2).is_some_and(u8::is_ascii_digit),
                _ => false,
            }
    })?;
    let (name, version) = (&stem[..split], &stem[split + 1..]);
    (!name.is_empty()).then_some(DistInfo { name, version })
}

/// `1.2`, `v1.2.3`: digits with at least one dot. A bare number is not
/// enough, because distribution names can end in one.
fn is_dotted_version(s: &str) -> bool {
    let s = s.strip_prefix('v').unwrap_or(s);
    s.contains('.')
        && s.split('.')
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> Option<(&str, &str)> {
        parse(s).map(|d| (d.name, d.version))
    }

    #[test]
    fn conventional_names() {
        assert_eq!(
            p("P/PL/PLICEASE/File-Which-1.27.tar.gz"),
            Some(("File-Which", "1.27"))
        );
        assert_eq!(p("Foo-Bar-1.24.1.tar.gz"), Some(("Foo-Bar", "1.24.1")));
        assert_eq!(p("Foo-v1.2.3.tgz"), Some(("Foo", "v1.2.3")));
        assert_eq!(p("Foo-Bar-0.01_01.zip"), Some(("Foo-Bar", "0.01_01")));
        assert_eq!(
            p("Net-IPv4Addr-0.10.tar.bz2"),
            Some(("Net-IPv4Addr", "0.10"))
        );
        assert_eq!(
            p("A1z-HTML5-Template-0.22.tar.gz"),
            Some(("A1z-HTML5-Template", "0.22"))
        );
    }

    #[test]
    fn version_with_a_numeric_suffix() {
        assert_eq!(p("Foo-Bar-0.6-1.tar.gz"), Some(("Foo-Bar", "0.6-1")));
        assert_eq!(p("Foo-v1.2.3-2.tar.gz"), Some(("Foo", "v1.2.3-2")));
        assert_eq!(p("Foo-89-1.0.tar.gz"), Some(("Foo-89", "1.0")));
        assert_eq!(p("1.0-2.tar.gz"), Some(("1.0", "2")));
        // Only an integer is taken as a suffix.
        assert_eq!(p("Foo-1.2-3.0.tar.gz"), Some(("Foo-1.2", "3.0")));
        assert_eq!(p("Foo-1.2-v3.tar.gz"), Some(("Foo-1.2", "v3")));
    }

    #[test]
    fn a_known_name_settles_ambiguity() {
        let version = |path, name| parse_as(path, name).map(|i| i.version);
        assert_eq!(version("Foo-1.2-3.tar.gz", "Foo"), Some("1.2-3"));
        assert_eq!(version("Foo-1.2-3.tar.gz", "Foo-1.2"), Some("3"));
        assert_eq!(version("Foo-1.2-3.0.tar.gz", "Foo-1.2"), Some("3.0"));
        assert_eq!(version("Foo-1.2-3.0.tar.gz", "Foo"), None);
        assert_eq!(version("Foo-1.2.tar.gz", "Bar"), None);
    }

    #[test]
    fn unconventional_names_are_rejected() {
        assert_eq!(p("Foo.tar.gz"), None);
        assert_eq!(p("Foo-Bar.tar.gz"), None);
        assert_eq!(p("Foo-1.0.rpm"), None);
        assert_eq!(p("-1.0.tar.gz"), None);
    }
}
