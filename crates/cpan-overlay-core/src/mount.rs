//! Where the overlay is mounted: at the root of a host, or below a path prefix
//! such as `/myprefix`. Everything else in this crate has paths without it.

use crate::manifest::Manifest;
use crate::redirect::Url;
use crate::route::{Route, route};

/// The key of the setting with the prefix. It belongs to the deployment and not to
/// the manifest, so activating another generation doesn't change it.
pub const PREFIX_KEY: &str = "path_prefix";

const MAX_LEN: usize = 255;

/// A path prefix, without a trailing slash. Empty for the root.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Prefix(String);

impl Prefix {
    /// From the setting, if there is one. `/a` and `/a/` are the same, and so are
    /// nothing, `/` and no setting. Only characters that always mean the same in a
    /// URL are allowed, so there is one spelling, and nothing to unescape.
    pub fn from_setting(value: Option<&str>) -> Result<Self, String> {
        let value = value.unwrap_or_default().trim();
        let path = value.strip_suffix('/').unwrap_or(value);
        if path.is_empty() {
            return Ok(Prefix::default());
        }
        let valid = |segment: &str| {
            !matches!(segment, "" | "." | "..")
                && segment
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b))
        };
        match path.strip_prefix('/') {
            Some(rest) if path.len() <= MAX_LEN && rest.split('/').all(valid) => {
                Ok(Prefix(path.to_string()))
            }
            _ => Err(format!(
                "{PREFIX_KEY} {value:?} must be a path like /cpan or /perl/cpan, of letters, \
                 digits, '-', '.', '_' and '~'"
            )),
        }
    }

    /// Empty, or like `/perl/cpan`.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn is_root(&self) -> bool {
        self.0.is_empty()
    }

    /// Whether the path of this URL ends with the prefix, and so can be the address
    /// of the overlay. Something in front of it can add more, or have another path.
    pub fn ends(&self, url: &Url) -> bool {
        url.path().trim_end_matches('/').ends_with(&self.0)
    }

    /// Route a request for `path`, which has the prefix. What is outside of it
    /// doesn't belong to the overlay, so that never goes upstream.
    pub fn route<'a>(&self, manifest: &'a Manifest, method: &str, path: &'a str) -> Route<'a> {
        match path.strip_prefix(&self.0) {
            // At the root there is always something left.
            Some("") if !self.is_root() => match method {
                "GET" | "HEAD" => Route::Mount,
                _ => Route::MethodNotAllowed,
            },
            Some(rest) if self.is_root() || rest.starts_with('/') => route(manifest, method, rest),
            _ => Route::NotFound,
        }
    }

    /// Make `site.public_url` the address of the overlay. Without a path it is only
    /// the host, so the prefix is added. With one it is the whole address already.
    pub fn complete(&self, manifest: &mut Manifest) {
        if self.is_root() {
            return;
        }
        if let Some(url) = &mut manifest.site.public_url {
            let host = url.trim_end_matches('/');
            if !host.split_once("://").is_some_and(|(_, h)| h.contains('/')) {
                *url = format!("{host}{}", self.0);
            }
        }
    }
}

impl std::fmt::Display for Prefix {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Manifest {
        Manifest::from_json(include_str!("../tests/fixtures/manifest.json")).unwrap()
    }

    fn prefix(s: &str) -> Prefix {
        Prefix::from_setting(Some(s)).unwrap()
    }

    #[test]
    fn settings() {
        for root in [None, Some(""), Some("/"), Some(" \n")] {
            assert!(Prefix::from_setting(root).unwrap().is_root(), "{root:?}");
        }
        for (setting, want) in [
            ("/myprefix", "/myprefix"),
            ("/myprefix/", "/myprefix"),
            ("/perl/cpan", "/perl/cpan"),
            (" /a-b_c.d~1\n", "/a-b_c.d~1"),
            ("/...", "/..."),
        ] {
            assert_eq!(prefix(setting).as_str(), want);
        }
        let long = format!("/{}", "a".repeat(MAX_LEN));
        for bad in [
            "myprefix",
            "//",
            "//myprefix",
            "/myprefix//",
            "/a//b",
            "/.",
            "/..",
            "/a/../b",
            "/a/./b",
            "/a%2Fb",
            "/a%2fb",
            "/%61",
            "/a\\b",
            "/a b",
            "/a?b",
            "/a#b",
            "/a+b",
            "/é",
            "https://example.com/a",
            &long,
        ] {
            let err = Prefix::from_setting(Some(bad)).unwrap_err();
            assert!(err.contains("path_prefix"), "{bad}: {err}");
        }
    }

    #[test]
    fn the_root_is_as_before() {
        let m = sample();
        let root = Prefix::default();
        for method in ["GET", "HEAD", "POST"] {
            for path in [
                "/",
                "",
                "/modules/02packages.details.txt.gz",
                "/authors/id/L/LO/LOCAL/CHECKSUMS",
                "/authors/id/L/LO/LOCAL/Personal-Tools-0.01.tar.gz",
                "/authors/id/A/AU/AUTHOR/Foo-1.0.tar.gz",
                "/api/v1",
                "//x",
                "/a/../b",
                "x",
            ] {
                assert_eq!(root.route(&m, method, path), route(&m, method, path));
            }
        }
    }

    #[test]
    fn the_same_below_a_prefix() {
        let m = sample();
        for p in ["/myprefix", "/perl/cpan", "/authors", "/api"].map(prefix) {
            for path in [
                "/",
                "/modules/02packages.details.txt.gz",
                "/modules/02packages.details.txt",
                "/authors/id/L/LO/LOCAL/CHECKSUMS",
                "/authors/id/L/LO/LOCAL/Personal-Tools-0.01.tar.gz",
                "/authors/id/L/LO/LOCAL/Personal-Tools-0.01.tar.gz.sha256",
                "/authors/id/L/LO/LOCAL/",
                "/authors/id/A/AU/AUTHOR/Foo%2B1.0.tar.gz",
                "/api/v1",
                // Not another prefix to remove.
                "/myprefix/",
                // Unsafe ones stay so.
                "//",
                "//authors/id/x",
                "/../x",
                "/a/%2e%2e/b",
                "/a%2fb",
            ] {
                for method in ["GET", "HEAD", "POST"] {
                    let full = format!("{p}{path}");
                    let want = route(&m, method, path);
                    assert_eq!(p.route(&m, method, &full), want, "{full}");
                }
            }
        }
        // Upstream gets the path without it.
        let path = "/myprefix/authors/id/A/AU/AUTHOR/Foo-1.0.tar.gz";
        assert_eq!(
            prefix("/myprefix").route(&m, "GET", path),
            Route::Upstream("/authors/id/A/AU/AUTHOR/Foo-1.0.tar.gz")
        );
    }

    #[test]
    fn the_mount_path_itself() {
        let m = sample();
        for p in ["/myprefix", "/perl/cpan"].map(prefix) {
            assert_eq!(p.route(&m, "GET", p.as_str()), Route::Mount);
            assert_eq!(p.route(&m, "HEAD", p.as_str()), Route::Mount);
            assert_eq!(p.route(&m, "POST", p.as_str()), Route::MethodNotAllowed);
        }
    }

    #[test]
    fn nothing_outside_goes_upstream() {
        let m = sample();
        let p = prefix("/perl/cpan");
        for path in [
            "",
            "/",
            "/perl",
            "/perl/",
            "/perl/cpan-other/",
            "/perl/cpanother/modules/02packages.details.txt.gz",
            "/perl/cpan%2Fmodules/02packages.details.txt.gz",
            "/perl/cpa%6e/",
            "/Perl/cpan/",
            "//perl/cpan/",
            "/x/../perl/cpan/",
            "/modules/02packages.details.txt.gz",
            "/authors/id/L/LO/LOCAL/CHECKSUMS",
            "/authors/id/A/AU/AUTHOR/Foo-1.0.tar.gz",
        ] {
            for method in ["GET", "HEAD", "POST"] {
                assert_eq!(p.route(&m, method, path), Route::NotFound, "{path}");
            }
        }
    }

    #[test]
    fn urls_that_end_with_it() {
        for (url, setting, want) in [
            ("http://a.example/cpan", "/cpan", true),
            ("http://a.example/cpan/", "/cpan", true),
            ("http://a.example/perl/cpan", "/cpan", true),
            ("http://a.example", "", true),
            ("http://a.example/x/", "", true),
            // Not the host, a part of a segment, or what follows the path.
            ("http://cpan", "/cpan", false),
            ("http://cpan/", "/cpan", false),
            ("http://a.example/mycpan", "/cpan", false),
            ("http://a.example/cpan/x", "/cpan", false),
            ("http://a.example/?x=/cpan", "/cpan", false),
            ("http://a.example/#/cpan", "/cpan", false),
            ("http://a.example/cpan", "/perl/cpan", false),
        ] {
            let got = prefix(setting).ends(&Url::parse(url).unwrap());
            assert_eq!(got, want, "{url} {setting}");
        }
    }

    #[test]
    fn public_urls() {
        for (url, setting, want) in [
            ("https://a.example", "/p", "https://a.example/p"),
            ("https://a.example/", "/p/q", "https://a.example/p/q"),
            ("http://a.example:8080", "/p", "http://a.example:8080/p"),
            // The whole address already.
            ("https://a.example/p", "/p", "https://a.example/p"),
            ("https://a.example/p/", "/p", "https://a.example/p/"),
            ("https://a.example/front", "/p", "https://a.example/front"),
            // As before.
            ("https://a.example/", "", "https://a.example/"),
            ("https://a.example/x", "", "https://a.example/x"),
        ] {
            let mut m = sample();
            m.site.public_url = Some(url.into());
            prefix(setting).complete(&mut m);
            assert_eq!(m.site.public_url.as_deref(), Some(want), "{url} {setting}");
        }
        let mut m = sample();
        m.site.public_url = None;
        prefix("/p").complete(&mut m);
        assert_eq!(m.site.public_url, None);
    }
}
