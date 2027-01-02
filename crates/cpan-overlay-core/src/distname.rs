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

/// The distribution name in a file name, if there is no doubt about it: a version can
/// only start in one place. This is stricter than having one of the [`readings`], as
/// `Foo-0.6-1.0` could be Foo 0.6-1.0 too, and `Foo-0.6-.7` could be Foo-0.6 .7.
pub fn certain_name(path: &str) -> Option<&str> {
    let info = split_last(path)?;
    // The version may go on after a '-', like `1.0-TRIAL`.
    let starts = info.name.split('-').skip(1).chain(info.version.split('-'));
    (starts.filter(|part| like_version(part)).count() == 1).then_some(info.name)
}

/// Every name that the distribution of the release `name` may have, if there is any doubt
/// about it. What follows the first `-` with something like a version after it may
/// belong to either. If there is no such `-`, the version may be anywhere, or missing.
pub fn possible_names(name: &str) -> impl Iterator<Item = &str> {
    let dashes = || name.match_indices('-').map(|(i, _)| i);
    let first = dashes().find(|i| like_version(&name[i + 1..]));
    let ends = dashes().filter(move |i| *i >= first.unwrap_or(0));
    ends.map(|i| &name[..i]).chain([name])
}

fn like_version(part: &str) -> bool {
    part.trim_start_matches(['v', 'V'])
        .starts_with(|c: char| c.is_ascii_digit() || c == '.')
}

/// `path` without the extension of an archive, if it has one.
pub(crate) fn stem(path: &str) -> Option<&str> {
    EXTENSIONS.iter().find_map(|ext| {
        // Nothing says that a path is ASCII, so `n` may be inside of a character.
        let n = path.len().checked_sub(ext.len())?;
        let (stem, end) = path.split_at_checked(n)?;
        end.eq_ignore_ascii_case(ext).then_some(stem)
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

    #[test]
    fn names_that_a_release_may_have() {
        for (release, want) in [
            ("Foo-Bar-1.0", vec!["Foo-Bar", "Foo-Bar-1.0"]),
            ("Foo-v1.0-TRIAL", vec!["Foo", "Foo-v1.0", "Foo-v1.0-TRIAL"]),
            ("A-Foo-0.6-x", vec!["A-Foo", "A-Foo-0.6", "A-Foo-0.6-x"]),
            ("Foo-0.6-1", vec!["Foo", "Foo-0.6", "Foo-0.6-1"]),
            ("Foo-Bar-r5", vec!["Foo", "Foo-Bar", "Foo-Bar-r5"]),
            ("Foo-.5", vec!["Foo", "Foo-.5"]),
            ("Foo", vec!["Foo"]),
            ("Foo-", vec!["Foo", "Foo-"]),
            ("é-1", vec!["é", "é-1"]),
        ] {
            assert_eq!(possible_names(release).collect::<Vec<_>>(), want);
        }
    }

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
    fn names_without_a_doubt() {
        for (path, want) in [
            ("A/AU/AUTHOR/Foo-Bar-1.0.tar.gz", Some("Foo-Bar")),
            ("Foo-v1.2.3.tar.gz", Some("Foo")),
            ("Foo-1.0-TRIAL.tar.gz", Some("Foo")),
            ("Foo-vendor-1.0.tar.gz", Some("Foo-vendor")),
            ("3Foo-1.0.tar.gz", Some("3Foo")),
            ("Foo-0.6-1.tar.gz", None),
            ("Foo-0.6-1.0.tar.gz", None),
            ("Foo-0.6-v1.tar.gz", None),
            ("Foo-v0.6-1.tar.gz", None),
            ("Foo-V0.6-1.tar.gz", None),
            ("Foo-.6-1.tar.gz", None),
            ("Foo-0.6-TRIAL-1.tar.gz", None),
            ("Foo-0.6-.7.tar.gz", None),
            ("Foo-0.6-v.7.tar.gz", None),
            ("Foo-0.6-TRIAL-.7.tar.gz", None),
            ("Foo-1.0-TRIAL2.tar.gz", Some("Foo")),
            ("Foo-1.0-vendor.tar.gz", Some("Foo")),
            ("Foo-89-1.0.tar.gz", None),
            ("Foo.tar.gz", None),
        ] {
            assert_eq!(certain_name(path), want, "{path}");
        }
    }

    #[test]
    fn names_that_are_not_ascii() {
        // `.tar.gz`, `.tgz` and others would start inside of the last character.
        assert_eq!(p("Foo-1.0😀.zip"), Some(("Foo", "1.0😀")));
        assert_eq!(p("Foo-1.0é.tar.gz"), Some(("Foo", "1.0é")));
        assert_eq!(p("Föö-0.6-1.tgz"), Some(("Föö", "0.6-1")));
        assert_eq!(certain_name("Föö-1.0😀.zip"), Some("Föö"));
        for path in ["😀", "a😀", "ab😀", "abc😀", "😀😀", "Foo-1.0.😀"] {
            assert_eq!(p(path), None, "{path}");
        }
    }

    #[test]
    fn unconventional_names_are_rejected() {
        assert_eq!(p("Foo.tar.gz"), None);
        assert_eq!(p("Foo-Bar.tar.gz"), None);
        assert_eq!(p("Foo-1.0.rpm"), None);
        assert_eq!(p("-1.0.tar.gz"), None);
    }
}
