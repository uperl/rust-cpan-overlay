//! Classify an incoming request path.

use crate::manifest::{Manifest, valid_file_name};
use crate::metacpan::Call;

#[derive(Debug, PartialEq, Eq)]
pub enum Route<'a> {
    /// The human-readable homepage.
    Home,
    /// How to configure clients.
    Configure,
    /// The icon of the pages.
    Favicon,
    /// The mount path without its `/`, only with a [`Prefix`](crate::Prefix).
    /// Relative links need that, so redirect to it.
    Mount,
    /// The merged `02packages.details.txt[.gz]`.
    Index {
        compressed: bool,
    },
    /// `CHECKSUMS` for the overlay author directory.
    Checksums,
    /// A path in the overlay namespace, relative to `authors/id/` and
    /// unescaped. [`lookup`](crate::lookup) says what is there, if anything.
    Archive(String),
    /// `<archive>.sha256`: the checksum, in `sha256sum -c` format, of the
    /// archive with this path.
    Sha256(String),
    /// The MetaCPAN-compatible API, if the manifest turns it on.
    MetaCpan(Call),
    /// Delegate to the upstream mirror (path as requested, with its leading `/`;
    /// see [`origin_url`]).
    Upstream(&'a str),
    /// Reserved local path with nothing at it (never delegated upstream).
    NotFound,
    MethodNotAllowed,
    BadRequest,
}

/// Route a request. `path` is the URL path without query string, and without the
/// prefix; see [`Prefix::route`](crate::Prefix::route).
pub fn route<'a>(manifest: &'a Manifest, method: &str, path: &'a str) -> Route<'a> {
    if manifest.metacpan.is_some()
        && let Some(rest) = path.strip_prefix("/metacpan")
        && (rest.is_empty() || rest.starts_with('/'))
    {
        return Route::MetaCpan(if is_safe_path(path) {
            Call::new(method, rest)
        } else {
            Call::BadPath
        });
    }
    if !is_safe_path(path) {
        return Route::BadRequest;
    }
    if method != "GET" && method != "HEAD" {
        return Route::MethodNotAllowed;
    }

    match path {
        "/" => return Route::Home,
        "/configure" => return Route::Configure,
        "/favicon.ico" => return Route::Favicon,
        "/modules/02packages.details.txt.gz" => return Route::Index { compressed: true },
        "/modules/02packages.details.txt" => return Route::Index { compressed: false },
        _ => {}
    }
    if path == "/api" || path.starts_with("/api/") {
        return Route::NotFound;
    }

    let ns_prefix = format!("/authors/id/{}/", manifest.namespace_dir());
    if let Some(file) = path.strip_prefix(&ns_prefix) {
        if file == "CHECKSUMS" {
            return Route::Checksums;
        }
        // The manifest and the catalog have it unescaped.
        let rel = path["/authors/id/".len()..]
            .replace("%2B", "+")
            .replace("%2b", "+");
        // No archive has a name that ends in `.sha256`.
        let (archive, sha256) = match rel.strip_suffix(".sha256") {
            Some(archive) => (archive, true),
            None => (rel.as_str(), false),
        };
        // Only plain file names are ever published, not directories.
        let file = &archive[ns_prefix.len() - "/authors/id/".len()..];
        return match (valid_file_name(file), sha256) {
            (false, _) => Route::NotFound,
            (true, true) => Route::Sha256(archive.to_string()),
            (true, false) => Route::Archive(rel),
        };
    }
    if path.trim_end_matches('/') == ns_prefix.trim_end_matches('/') {
        return Route::NotFound;
    }

    Route::Upstream(path)
}

/// The URL of `path` at an origin: a request path, or the `object` of an
/// artifact. A `+` in it is sent as `%2B`, which means the same in a path, but
/// some origins (S3, and so `cpan.metacpan.org`) take a literal one for a space.
/// The `query` is left alone, since a `+` can really be a space there.
pub fn origin_url(base_url: &str, path: &str, query: Option<&str>) -> String {
    let mut url = format!(
        "{}/{}",
        base_url.trim_end_matches('/'),
        path.strip_prefix('/')
            .unwrap_or(path)
            .replace("%2b", "%2B")
            .replace('+', "%2B")
    );
    if let Some(q) = query {
        url.push('?');
        url.push_str(q);
    }
    url
}

/// Absolute, normalised, printable ASCII path with no traversal, empty
/// segments, backslashes or percent-encoded separators/dots.
fn is_safe_path(path: &str) -> bool {
    if !path.starts_with('/') || path.len() > 1024 {
        return false;
    }
    if !path.bytes().all(|b| b.is_ascii_graphic()) || path.contains('\\') {
        return false;
    }
    let lower = path.to_ascii_lowercase();
    if ["%2e", "%2f", "%5c", "%00"]
        .iter()
        .any(|s| lower.contains(s))
    {
        return false;
    }
    let inner = path[1..].strip_suffix('/').unwrap_or(&path[1..]);
    inner.is_empty()
        || inner
            .split('/')
            .all(|s| !s.is_empty() && s != "." && s != "..")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m() -> Manifest {
        Manifest::from_json(include_str!("../tests/fixtures/manifest.json")).unwrap()
    }

    #[test]
    fn routes() {
        let m = m();
        assert_eq!(route(&m, "GET", "/"), Route::Home);
        assert_eq!(route(&m, "HEAD", "/configure"), Route::Configure);
        assert_eq!(route(&m, "GET", "/favicon.ico"), Route::Favicon);
        assert_eq!(route(&m, "HEAD", "/favicon.ico"), Route::Favicon);
        assert_eq!(route(&m, "POST", "/favicon.ico"), Route::MethodNotAllowed);
        assert_eq!(route(&m, "POST", "/configure"), Route::MethodNotAllowed);
        assert_eq!(
            route(&m, "HEAD", "/modules/02packages.details.txt.gz"),
            Route::Index { compressed: true }
        );
        assert_eq!(
            route(&m, "GET", "/modules/02packages.details.txt"),
            Route::Index { compressed: false }
        );
        assert_eq!(
            route(&m, "GET", "/authors/id/L/LO/LOCAL/CHECKSUMS"),
            Route::Checksums
        );
        // Whether or not the manifest selects it.
        for file in ["Personal-Tools-0.01.tar.gz", "Nope-1.0.tar.gz"] {
            let archive = format!("L/LO/LOCAL/{file}");
            assert_eq!(
                route(&m, "GET", &format!("/authors/id/{archive}")),
                Route::Archive(archive.clone())
            );
            assert_eq!(
                route(&m, "GET", &format!("/authors/id/{archive}.sha256")),
                Route::Sha256(archive)
            );
        }
        for other in ["", ".sha256", "sub/Foo-1.0.tar.gz", "sub/"] {
            let path = format!("/authors/id/L/LO/LOCAL/{other}");
            assert_eq!(route(&m, "GET", &path), Route::NotFound, "{path}");
        }
        assert_eq!(route(&m, "GET", "/authors/id/L/LO/LOCAL"), Route::NotFound);
        assert_eq!(route(&m, "GET", "/api/v1/status"), Route::NotFound);
        assert_eq!(
            route(&m, "GET", "/authors/id/A/AU/AUTHOR/Foo-Bar-1.24.tar.gz"),
            Route::Upstream("/authors/id/A/AU/AUTHOR/Foo-Bar-1.24.tar.gz")
        );
        assert_eq!(
            route(&m, "GET", "/modules/03modlist.data.gz"),
            Route::Upstream("/modules/03modlist.data.gz")
        );
        // Other authors' (signed) CHECKSUMS are upstream's business.
        assert_eq!(
            route(&m, "GET", "/authors/id/A/AU/AUTHOR/CHECKSUMS"),
            Route::Upstream("/authors/id/A/AU/AUTHOR/CHECKSUMS")
        );
    }

    #[test]
    fn metacpan() {
        use crate::resolve::Name;
        let mut m = m();
        let path = "/metacpan/v1/download_url/Foo::Bar";
        assert_eq!(route(&m, "GET", path), Route::Upstream(path));
        assert_eq!(route(&m, "POST", path), Route::MethodNotAllowed);

        m.metacpan = Some(crate::manifest::MetaCpan {
            backend: "github".into(),
        });
        let module = |name: &str| Call::DownloadUrl(Name::Module(name.into()));
        let distribution = |name: &str| Call::DownloadUrl(Name::Distribution(name.into()));
        let release = |name: &str| Call::Release {
            author: "AUTHOR".into(),
            name: name.into(),
        };
        for (path, want) in [
            ("/v1/download_url/Foo::Bar", module("Foo::Bar")),
            ("/v1/download_url/Foo%3A%3aBar", module("Foo::Bar")),
            ("/v1/download_url/perl", distribution("perl")),
            (
                "/v1/download_url/distribution/Foo-Bar",
                distribution("Foo-Bar"),
            ),
            (
                "/v1/download_url/distribution/Foo%2BBar",
                distribution("Foo+Bar"),
            ),
            ("/v1/download_url/Foo-Bar", Call::NoSuchName),
            ("/v1/download_url/Foo%20Bar", Call::NoSuchName),
            ("/v1/download_url/%ff", Call::NoSuchName),
            ("/v1/download_url/distribution/Foo::Bar", Call::NoSuchName),
            ("/v1/download_url", Call::Unsupported),
            ("/v1/download_url/a/b", Call::Unsupported),
            ("/v1/download_url/distribution/a/b", Call::Unsupported),
            (
                "/v1/module/Foo::Bar",
                Call::Document(Name::Module("Foo::Bar".into())),
            ),
            // It is no module, and so MetaCPAN won't have it.
            (
                "/v1/module/perl",
                Call::Document(Name::Module("perl".into())),
            ),
            (
                "/v1/release/perl",
                Call::Document(Name::Distribution("perl".into())),
            ),
            ("/v1/module/Foo-Bar", Call::NoSuchName),
            ("/v1/release/Foo::Bar", Call::NoSuchName),
            ("/v1/release/AUTHOR/Foo-Bar-1.0", release("Foo-Bar-1.0")),
            ("/v1/release/AUTHOR/Foo%2bBar,1:~2", release("Foo+Bar,1:~2")),
            ("/v1/release/AUTHOR/Foo%20Bar-1.0", Call::NoSuchName),
            ("/v1/release/AUTHOR/Foo%2FBar-1.0", Call::BadPath),
            ("/v1/release/AUTHOR/%ff", Call::NoSuchName),
            ("/v1/release/AUTHOR/", Call::NoSuchName),
            // Not one release, but all of them.
            ("/v1/release/versions/Foo-Bar", Call::Unsupported),
            ("/v1/release/author/Foo-Bar-1.0", Call::Unsupported),
            ("/v1/release/AUTHOR/Foo-Bar-1.0/x", Call::Unsupported),
            ("/v1/release/recent", Call::Unsupported),
            ("/v1/release/_search", Call::Unsupported),
            ("/v1/module/_search", Call::Unsupported),
            ("/v1/", Call::Unsupported),
            ("/v2/download_url/Foo", Call::Unsupported),
            ("/", Call::Unsupported),
            ("", Call::Unsupported),
            ("/v1/../x", Call::BadPath),
            ("/v1//download_url/Foo", Call::BadPath),
        ] {
            let path = format!("/metacpan{path}");
            assert_eq!(route(&m, "GET", &path), Route::MetaCpan(want), "{path}");
        }
        assert_eq!(route(&m, "POST", path), Route::MetaCpan(Call::Unsupported));
        for (path, want) in [
            ("/v1/release/_search", Call::SearchReleases),
            ("/v1/file/_search", Call::Unsupported),
            ("/v1/module/_search", Call::Unsupported),
            ("/v1/release/Foo-Bar", Call::Unsupported),
            ("/v1/release/AUTHOR/Foo-Bar-1.0", Call::Unsupported),
        ] {
            let path = format!("/metacpan{path}");
            assert_eq!(route(&m, "POST", &path), Route::MetaCpan(want), "{path}");
        }
        assert_eq!(
            route(&m, "GET", "/metacpan-other"),
            Route::Upstream("/metacpan-other")
        );
    }

    #[test]
    fn suppressed_distributions_stay_downloadable() {
        let mut v: serde_json::Value =
            serde_json::from_str(include_str!("../tests/fixtures/manifest.json")).unwrap();
        v["distributions"] = serde_json::json!([
            {"name": "Foo-Bar", "kind": "suppressed", "rationale": "Broken",
             "upstream": {"path": "A/AU/AUTHOR/Foo-Bar-1.24.tar.gz", "version": "1.24"}}
        ]);
        let m = Manifest::from_json(&v.to_string()).unwrap();
        let path = "/authors/id/A/AU/AUTHOR/Foo-Bar-1.24.tar.gz";
        assert_eq!(route(&m, "GET", path), Route::Upstream(path));
    }

    #[test]
    fn archives_are_found_with_an_escaped_plus() {
        let m = m();
        let archive = "L/LO/LOCAL/Personal+Tools-0.01.tar.gz";
        for plus in ["+", "%2B", "%2b"] {
            let path = format!("/authors/id/L/LO/LOCAL/Personal{plus}Tools-0.01.tar.gz");
            assert_eq!(route(&m, "GET", &path), Route::Archive(archive.into()));
            let path = format!("{path}.sha256");
            assert_eq!(route(&m, "GET", &path), Route::Sha256(archive.into()));
        }
        // Nothing else is decoded, nor is an escaped `%`.
        for name in ["Personal+Tool%73", "Personal%252BTools"] {
            let path = format!("/authors/id/L/LO/LOCAL/{name}-0.01.tar.gz");
            assert_eq!(route(&m, "GET", &path), Route::NotFound, "{path}");
        }
    }

    #[test]
    fn origin_urls_have_an_escaped_plus() {
        for plus in ["+", "%2B", "%2b"] {
            let path = format!("/authors/id/I/IL/ILYAZ/os2/582{plus}/a{plus}b.zip");
            assert_eq!(
                origin_url("https://cpan.example/", &path, None),
                "https://cpan.example/authors/id/I/IL/ILYAZ/os2/582%2B/a%2Bb.zip"
            );
        }
        assert_eq!(
            origin_url("https://h.example/sub", "/a+b", Some("q=c+d%2be")),
            "https://h.example/sub/a%2Bb?q=c+d%2be"
        );
        assert_eq!(
            origin_url("https://h.example", "v1/a+b%20c", None),
            "https://h.example/v1/a%2Bb%20c"
        );
        assert_eq!(
            origin_url("https://h.example", "/a/", None),
            "https://h.example/a/"
        );
    }

    #[test]
    fn rejects() {
        let m = m();
        assert_eq!(route(&m, "POST", "/"), Route::MethodNotAllowed);
        for bad in [
            "",
            "authors",
            "/authors/../etc/passwd",
            "/authors//id",
            "/authors/./id",
            "/authors/%2e%2e/x",
            "/authors/a+%2Fb",
            "/authors/%2B%2e%2e",
            "/authors/id\\x",
            "/a b",
        ] {
            assert_eq!(route(&m, "GET", bad), Route::BadRequest, "{bad:?}");
        }
    }
}
