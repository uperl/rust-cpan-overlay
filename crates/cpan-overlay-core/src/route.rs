//! Classify an incoming request path.

use crate::manifest::{Distribution, Manifest};

#[derive(Debug, PartialEq, Eq)]
pub enum Route<'a> {
    /// The human-readable homepage.
    Home,
    /// The merged `02packages.details.txt[.gz]`.
    Index {
        compressed: bool,
    },
    /// `CHECKSUMS` for the overlay author directory.
    Checksums,
    /// A custom artifact in the overlay namespace.
    Artifact(&'a Distribution),
    /// `<artifact>.sha256`: the artifact's checksum in `sha256sum -c` format.
    Sha256(&'a Distribution),
    /// Delegate to the upstream mirror (path as requested, with its leading `/`;
    /// see [`origin_url`]).
    Upstream(&'a str),
    /// Reserved local path with nothing at it (never delegated upstream).
    NotFound,
    MethodNotAllowed,
    BadRequest,
}

/// Route a request. `path` is the URL path without query string.
pub fn route<'a>(manifest: &'a Manifest, method: &str, path: &'a str) -> Route<'a> {
    if !is_safe_path(path) {
        return Route::BadRequest;
    }
    if method != "GET" && method != "HEAD" {
        return Route::MethodNotAllowed;
    }

    match path {
        "/" => return Route::Home,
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
        // The manifest has it unescaped.
        let rel = path["/authors/id/".len()..]
            .replace("%2B", "+")
            .replace("%2b", "+");
        if let Some(d) = manifest.distribution_by_path(&rel) {
            return Route::Artifact(d);
        }
        if let Some(d) = rel
            .strip_suffix(".sha256")
            .and_then(|r| manifest.distribution_by_path(r))
        {
            return Route::Sha256(d);
        }
        return Route::NotFound;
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
        assert!(matches!(
            route(&m, "GET", "/authors/id/L/LO/LOCAL/Personal-Tools-0.01.tar.gz"),
            Route::Artifact(d) if d.name == "Personal-Tools"
        ));
        assert!(matches!(
            route(&m, "GET", "/authors/id/L/LO/LOCAL/Personal-Tools-0.01.tar.gz.sha256"),
            Route::Sha256(d) if d.name == "Personal-Tools"
        ));
        assert_eq!(
            route(&m, "GET", "/authors/id/L/LO/LOCAL/Nope-1.0.tar.gz.sha256"),
            Route::NotFound
        );
        assert_eq!(
            route(&m, "GET", "/authors/id/L/LO/LOCAL/Nope-1.0.tar.gz"),
            Route::NotFound
        );
        assert_eq!(route(&m, "GET", "/authors/id/L/LO/LOCAL/"), Route::NotFound);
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
    fn artifacts_are_found_with_an_escaped_plus() {
        let mut v: serde_json::Value =
            serde_json::from_str(include_str!("../tests/fixtures/manifest.json")).unwrap();
        v["distributions"][1]["name"] = "Personal+Tools".into();
        v["distributions"][1]["path"] = "L/LO/LOCAL/Personal+Tools-0.01.tar.gz".into();
        let m = Manifest::from_json(&v.to_string()).unwrap();
        for plus in ["+", "%2B", "%2b"] {
            let path = format!("/authors/id/L/LO/LOCAL/Personal{plus}Tools-0.01.tar.gz");
            assert!(
                matches!(route(&m, "GET", &path), Route::Artifact(d) if d.name == "Personal+Tools"),
                "{path}"
            );
            let path = format!("{path}.sha256");
            assert!(
                matches!(route(&m, "GET", &path), Route::Sha256(d) if d.name == "Personal+Tools"),
                "{path}"
            );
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
