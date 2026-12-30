//! Fastly Compute adapter: configuration from Config Store, artifacts from
//! HTTP backends or KV, merged index cached in the Fastly cache.

use std::io::{Read, Write};
use std::time::Duration;

use cpan_overlay_core::catalog::Catalog;
use cpan_overlay_core::index::SuppressedPackages;
use cpan_overlay_core::manifest::{Backend, Backends, Delivery, Manifest};
use cpan_overlay_core::redirect::{self, FollowError, Followed, Hop, Reply, Target, Url};
use cpan_overlay_core::{
    Lookup, Route, Source, Stored, checksums, home, index, load_catalog, lookup, origin_url,
    sha256_hex,
};
use fastly::backend::{Backend as FastlyBackend, BackendCreationError};
use fastly::cache::{core as cache_core, simple as cache};
use fastly::http::{Method, StatusCode, header};
use fastly::{Body, ConfigStore, KVStore, Request, Response};

/// Config Store holding the manifest and catalog generations.
const CONFIG_STORE: &str = "cpan_overlay";
/// Bump when the cached index representation changes.
const CACHE_FORMAT: &str = "v1";
/// How long a last-known-good index is kept for upstream outages.
const LAST_KNOWN_GOOD_TTL: Duration = Duration::from_secs(7 * 24 * 3600);

/// Request headers worth forwarding to artifact/upstream origins. Notably
/// not `Authorization` or `Cookie`.
const FORWARD_REQUEST_HEADERS: &[&str] = &[
    "range",
    "if-range",
    "if-none-match",
    "if-modified-since",
    "accept-encoding",
];
const FORWARD_RESPONSE_HEADERS: &[&str] = &[
    "content-type",
    "content-length",
    "content-range",
    "content-encoding",
    "accept-ranges",
    "etag",
    "last-modified",
    "cache-control",
    "expires",
];

struct Config {
    generation: String,
    manifest: Manifest,
    /// Identity of the exact manifest bytes, so cache keys change even if a
    /// generation name is reused.
    digest: String,
}

pub fn handle(req: Request) -> Response {
    let config = match load_config() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("configuration unavailable: {e}");
            return text(
                StatusCode::SERVICE_UNAVAILABLE,
                "overlay configuration is unavailable\n",
            );
        }
    };
    let head = req.get_method() == Method::HEAD;
    let path = req.get_path().to_string();
    let mut resp = match cpan_overlay_core::route(&config.manifest, req.get_method_str(), &path) {
        Route::Home => html(home::render(
            &config.manifest,
            suppressed_packages(&config).as_ref(),
        )),
        Route::Index { compressed } => serve_index(&config, &req, compressed),
        // Only these need the catalog, so nothing else depends on it.
        Route::Checksums => {
            match checksums::render(&config.manifest, &Source::new(&read_catalog())) {
                Ok(body) => text(StatusCode::OK, &body),
                Err(why) => catalog_unavailable(&why),
            }
        }
        Route::Archive(path) => {
            serve_published(&config.manifest, &path, |d| serve_artifact(d, &req))
        }
        Route::Sha256(path) => serve_published(&config.manifest, &path, |d| {
            text(StatusCode::OK, &d.sha256_line())
        }),
        Route::Upstream(p) => serve_upstream(&config.manifest, p, &req),
        Route::NotFound => text(StatusCode::NOT_FOUND, "not found\n"),
        Route::MethodNotAllowed => text(StatusCode::METHOD_NOT_ALLOWED, "method not allowed\n")
            .with_header(header::ALLOW, "GET, HEAD"),
        Route::BadRequest => text(StatusCode::BAD_REQUEST, "bad request\n"),
    };
    resp.set_header("x-cpan-overlay-generation", &config.generation);
    if head {
        // Keep Content-Length from the full representation.
        let len = resp
            .get_header_str(header::CONTENT_LENGTH)
            .map(str::to_string);
        let _ = resp.take_body();
        if let Some(len) = len {
            resp.set_header(header::CONTENT_LENGTH, len);
        }
    }
    resp
}

/// Config Store layout:
///
/// * `active` — the generation to serve, e.g. `2026-11-26.1`
/// * `manifest_<generation>` — the manifest JSON, or
/// * `manifest_<generation>_parts` = N plus `manifest_<generation>_0` ..
///   `manifest_<generation>_<N-1>`, concatenated, for manifests larger than
///   one Config Store value.
fn load_config() -> Result<Config, String> {
    let store =
        ConfigStore::try_open(CONFIG_STORE).map_err(|e| format!("open {CONFIG_STORE}: {e:?}"))?;
    let get = |key: &str| store.try_get(key).map_err(|e| format!("read {key}: {e:?}"));
    let generation = get("active")?.ok_or("no active generation")?;
    if generation.is_empty()
        || !generation
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.'))
    {
        return Err(format!("invalid generation name {generation:?}"));
    }
    let key = format!("manifest_{}", generation.replace('.', "_"));
    let json = match get(&format!("{key}_parts"))? {
        Some(n) => {
            let n: usize = n
                .trim()
                .parse()
                .map_err(|_| format!("{key}_parts is not a number"))?;
            let mut json = String::new();
            for i in 0..n {
                json.push_str(&get(&format!("{key}_{i}"))?.ok_or(format!("missing {key}_{i}"))?);
            }
            json
        }
        None => get(&key)?.ok_or(format!("missing {key}"))?,
    };
    let manifest = Manifest::from_json(&json).map_err(|e| e.to_string())?;
    Ok(Config {
        generation,
        digest: sha256_hex(json.as_bytes())[..16].to_string(),
        manifest,
    })
}

/// `catalog_mode`, and unless that is `legacy`, `catalog` (a number N),
/// `catalog_<N>` (the header) and `catalog_<N>_0` .. from the Config Store.
fn read_catalog() -> Result<Option<Catalog>, String> {
    let store =
        ConfigStore::try_open(CONFIG_STORE).map_err(|e| format!("open {CONFIG_STORE}: {e:?}"))?;
    load_catalog(|key| store.try_get(key).map_err(|e| format!("{e:?}")))
}

// ---------------------------------------------------------------------------
// Merged index
// ---------------------------------------------------------------------------

fn index_key(config: &Config) -> String {
    format!(
        "cpan-overlay:index:{CACHE_FORMAT}:{}:{}",
        config.generation, config.digest
    )
}

/// What the last build of the index left out, if it is still cached here. The
/// homepage is not worth building the index for.
fn suppressed_packages(config: &Config) -> Option<SuppressedPackages> {
    config.manifest.suppressions().next()?;
    let body = cache::get(suppressed_key(&index_key(config))).ok()??;
    serde_json::from_slice(&body.into_bytes()).ok()
}

fn suppressed_key(index_key: &str) -> String {
    format!("{index_key}:suppressed")
}

/// A new index, and what goes with it.
struct Built {
    /// `<etag>\n<gzip bytes>`, as it is cached.
    blob: Vec<u8>,
    suppressed: SuppressedPackages,
}

fn serve_index(config: &Config, req: &Request, compressed: bool) -> Response {
    let key = index_key(config);
    let suppressed_key = suppressed_key(&key);
    let lkg_key = format!("{key}:last-known-good");
    let ttl = Duration::from_secs(config.manifest.upstream.refresh_seconds.into());

    let mut rebuilt = None;
    let cached = cache::get_or_set_with(key, || {
        let built = build_index(&config.manifest)?;
        let blob = built.blob.clone();
        rebuilt = Some(built);
        Ok(cache::CacheEntry {
            value: blob.into(),
            ttl,
        })
    });
    let blob = match cached {
        Ok(Some(body)) => body.into_bytes(),
        Ok(None) => unreachable!("closure returns a value"),
        Err(e) => {
            eprintln!("merged index unavailable: {e}");
            match cache::get(lkg_key.clone()) {
                Ok(Some(body)) => {
                    eprintln!("serving last-known-good index");
                    body.into_bytes()
                }
                _ => {
                    return text(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "the overlay index cannot be built right now; refusing to serve an unpatched index\n",
                    )
                    .with_header(header::RETRY_AFTER, "60");
                }
            }
        }
    };
    if let Some(fresh) = rebuilt {
        // Kept as long as the index that it is about can be served.
        if !fresh.suppressed.is_empty() {
            match serde_json::to_vec(&fresh.suppressed) {
                Ok(json) => store(&suppressed_key, json),
                Err(e) => eprintln!("cannot encode suppressed packages: {e}"),
            }
        }
        store(&lkg_key, fresh.blob);
    }

    let Some(nl) = blob.iter().position(|&b| b == b'\n') else {
        return text(StatusCode::INTERNAL_SERVER_ERROR, "corrupt cached index\n");
    };
    let etag = String::from_utf8_lossy(&blob[..nl]).to_string();
    let gz = &blob[nl + 1..];

    let (etag, body, content_type) = if compressed {
        (format!("\"{etag}\""), gz.to_vec(), "application/x-gzip")
    } else {
        let mut plain = Vec::new();
        if let Err(e) = flate2::read::GzDecoder::new(gz).read_to_end(&mut plain) {
            eprintln!("cannot decompress cached index: {e}");
            return text(StatusCode::INTERNAL_SERVER_ERROR, "corrupt cached index\n");
        }
        (
            format!("\"{etag}-plain\""),
            plain,
            "text/plain; charset=utf-8",
        )
    };

    if req
        .get_header_str(header::IF_NONE_MATCH)
        .is_some_and(|v| v.split(',').any(|t| t.trim() == etag || t.trim() == "*"))
    {
        return Response::from_status(StatusCode::NOT_MODIFIED).with_header(header::ETAG, etag);
    }
    Response::from_status(StatusCode::OK)
        .with_header(header::CONTENT_TYPE, content_type)
        .with_header(header::CONTENT_LENGTH, body.len().to_string())
        .with_header(header::ETAG, etag)
        .with_header(
            header::CACHE_CONTROL,
            format!(
                "public, max-age={}",
                config.manifest.upstream.refresh_seconds
            ),
        )
        .with_body(body)
}

fn build_index(manifest: &Manifest) -> Result<Built, fastly::Error> {
    let name = &manifest.upstream.backend;
    let (_, base_url) = http_backend(manifest, name)
        .ok_or_else(|| fastly::Error::msg("upstream backend is not http"))?;
    let url = format!("{base_url}/modules/02packages.details.txt.gz");
    let resp = fetch(&manifest.backends, name, &Method::GET, &url, None)
        .map_err(|e| fastly::Error::msg(format!("upstream index: {e}")))?;
    if resp.status != 200 {
        return Err(fastly::Error::msg(format!(
            "upstream index {} returned {}",
            resp.url, resp.status
        )));
    }
    let resp = resp.response;
    // Keep peak memory down: drop each stage's input as soon as possible.
    let text = {
        let gz = resp.into_body_bytes();
        index::decode_index(&gz, index::DEFAULT_MAX_INDEX_BYTES)?
    };
    let upstream = index::Index::parse(&text)?;
    let merged = index::merge(&upstream, manifest)?;
    drop(upstream);
    for w in &merged.warnings {
        eprintln!("warning: {w}");
    }
    let gz = merged.to_gz_bytes()?;
    let mut blob = sha256_hex(&gz).as_bytes()[..32].to_vec();
    blob.push(b'\n');
    blob.extend_from_slice(&gz);
    Ok(Built {
        blob,
        suppressed: merged.suppressed_packages,
    })
}

fn store(key: &str, blob: Vec<u8>) {
    let result: Result<(), fastly::Error> = (|| {
        let mut body = cache_core::insert(key.to_string().into(), LAST_KNOWN_GOOD_TTL).execute()?;
        body.write_all(&blob)?;
        body.finish()?;
        Ok(())
    })();
    if let Err(e) = result {
        eprintln!("cannot store {key}: {e}");
    }
}

// ---------------------------------------------------------------------------
// Artifacts and upstream delegation
// ---------------------------------------------------------------------------

fn http_backend<'a>(manifest: &'a Manifest, name: &'a str) -> Option<(&'a str, &'a str)> {
    match manifest.backends.get(name)? {
        Backend::Http { base_url, .. } => Some((name, base_url.trim_end_matches('/'))),
        Backend::Kv { .. } => None,
    }
}

/// Answer for a path in the overlay namespace, with `found` if it is there.
fn serve_published(
    manifest: &Manifest,
    path: &str,
    found: impl FnOnce(&Stored) -> Response,
) -> Response {
    match lookup(manifest, &Source::new(&read_catalog()), path) {
        Lookup::Found(d) => found(&d),
        Lookup::Withdrawn(w) => no_store(text(StatusCode::GONE, &format!("{w}\n"))),
        Lookup::NotFound => no_store(text(StatusCode::NOT_FOUND, "not found\n")),
        Lookup::Unavailable(why) => catalog_unavailable(&why),
    }
}

fn catalog_unavailable(why: &str) -> Response {
    eprintln!("catalog unavailable: {why}");
    no_store(text(
        StatusCode::SERVICE_UNAVAILABLE,
        "the overlay catalog is unavailable\n",
    ))
    .with_header(header::RETRY_AFTER, "60")
}

/// The answer can be different as soon as another generation arrives.
fn no_store(resp: Response) -> Response {
    resp.with_header(header::CACHE_CONTROL, "no-store")
}

/// Without the manifest, whose backends may not be the ones `d` refers to.
fn serve_artifact(d: &Stored, req: &Request) -> Response {
    match d.backends.get(d.backend) {
        Some(Backend::Http {
            base_url, delivery, ..
        }) => {
            let url = origin_url(base_url, d.object, None);
            match delivery {
                Delivery::Redirect => redirect(&url),
                Delivery::Proxy => proxy(d.backends, d.backend, &url, req, true),
            }
        }
        Some(Backend::Kv { store }) => serve_kv(store, d),
        None => text(StatusCode::INTERNAL_SERVER_ERROR, "backend missing\n"),
    }
}

fn serve_kv(store: &str, d: &Stored) -> Response {
    let store_handle = match KVStore::open(store) {
        Ok(Some(s)) => s,
        Ok(None) => {
            eprintln!("KV store {store} is not linked");
            return text(StatusCode::BAD_GATEWAY, "artifact store unavailable\n");
        }
        Err(e) => {
            eprintln!("KV store {store} unavailable: {e:?}");
            return text(StatusCode::BAD_GATEWAY, "artifact store unavailable\n");
        }
    };
    match store_handle.lookup(d.object) {
        Ok(mut found) => {
            let body = found.take_body();
            let mut resp = Response::from_status(StatusCode::OK)
                .with_header(header::CONTENT_TYPE, content_type(d.path))
                .with_header(header::ETAG, format!("\"{}\"", &d.sha256[..32]))
                .with_header(header::CACHE_CONTROL, "public, max-age=31536000, immutable")
                .with_body(body);
            if let Some(size) = d.size {
                resp.set_header(header::CONTENT_LENGTH, size.to_string());
            }
            resp
        }
        Err(e) => {
            // The artifact is in the index; its absence is a server fault and
            // must never fall back to upstream bytes.
            eprintln!("artifact {} missing from KV store {store}: {e:?}", d.object);
            text(
                StatusCode::BAD_GATEWAY,
                "configured artifact is unavailable\n",
            )
        }
    }
}

fn serve_upstream(manifest: &Manifest, path: &str, req: &Request) -> Response {
    let name = &manifest.upstream.backend;
    let Some(Backend::Http {
        base_url, delivery, ..
    }) = manifest.backends.get(name)
    else {
        return text(
            StatusCode::INTERNAL_SERVER_ERROR,
            "upstream misconfigured\n",
        );
    };
    let url = origin_url(base_url, path, req.get_query_str());
    match delivery {
        Delivery::Redirect => redirect(&url),
        Delivery::Proxy => proxy(&manifest.backends, name, &url, req, false),
    }
}

/// Fetch `url` from `backend` and stream it back. For overlay artifacts
/// (`custom`), any failure is a 502: an indexed custom artifact that cannot
/// be fetched is a fault, not a "not found".
fn proxy(backends: &Backends, backend: &str, url: &str, req: &Request, custom: bool) -> Response {
    let fetched = match fetch(backends, backend, req.get_method(), url, Some(req)) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("backend {backend}: {e}");
            let msg = match e {
                FollowError::Transport { .. } => "upstream request failed\n",
                _ if custom => "configured artifact is unavailable\n",
                _ => "upstream redirected unexpectedly\n",
            };
            return text(StatusCode::BAD_GATEWAY, msg);
        }
    };
    let status = StatusCode::from_u16(fetched.status).unwrap_or(StatusCode::BAD_GATEWAY);
    let ok = status.is_success() || status == StatusCode::NOT_MODIFIED;
    if custom && !ok {
        eprintln!(
            "backend {backend} returned {status} for custom artifact {}",
            fetched.url
        );
        return text(
            StatusCode::BAD_GATEWAY,
            "configured artifact is unavailable\n",
        );
    }
    if fetched.redirects > 0 {
        eprintln!(
            "backend {backend}: {url} served from {} after {} redirect(s)",
            fetched.url.host_str().unwrap_or("?"),
            fetched.redirects
        );
    }
    let resp = fetched.response;
    let mut client = Response::from_status(status);
    for name in FORWARD_RESPONSE_HEADERS {
        if let Some(v) = resp.get_header(*name) {
            client.set_header(*name, v.clone());
        }
    }
    client.set_body(resp.into_body());
    client
}

/// Request `url` from the HTTP backend `name`, following redirects only as
/// that backend's `redirects` policy allows. Every hop gets the same method
/// and the same client-safe headers (range and conditionals included, never
/// `Authorization` or `Cookie`). The final response is returned whatever its
/// status; redirect responses that are not followed are errors.
fn fetch(
    backends: &Backends,
    name: &str,
    method: &Method,
    url: &str,
    client: Option<&Request>,
) -> Result<Followed<Response>, FollowError<fastly::Error>> {
    let (base_url, policy) = match backends.get(name) {
        Some(Backend::Http {
            base_url,
            redirects,
            ..
        }) => (base_url.as_str(), redirects.as_ref()),
        _ => ("", None),
    };
    let (Ok(base), Ok(start)) = (Url::parse(base_url), Url::parse(url)) else {
        return Err(FollowError::Transport {
            url: url.to_string(),
            error: fastly::Error::msg(format!("backend {name} cannot fetch {url:?}")),
        });
    };
    redirect::follow(&base, policy, start, |hop: &Hop| {
        let mut out = Request::new(method.clone(), hop.url.as_str());
        if let Some(client) = client {
            for h in FORWARD_REQUEST_HEADERS {
                if let Some(v) = client.get_header(*h) {
                    out.set_header(*h, v.clone());
                }
            }
        }
        // Origin-specific credentials, when backends gain them, may only be
        // attached when hop.is_origin().
        let resp = match &hop.target {
            Target::Origin => out.send(name)?,
            Target::Static { backend, .. } => out.send(*backend)?,
            Target::Dynamic { host } => out.send(dynamic_backend(host)?)?,
        };
        Ok(Reply {
            status: resp.get_status().as_u16(),
            location: resp.get_header_str(header::LOCATION).map(str::to_string),
            response: resp,
        })
    })
}

/// A TLS backend for an allow-listed redirect host: port 443, SNI, `Host`
/// and certificate verification all for `host`. Needs dynamic backends to be
/// enabled for the service; otherwise name a static backend in the allow
/// list entry.
fn dynamic_backend(host: &str) -> Result<FastlyBackend, fastly::Error> {
    let name = format!("redirect-{host}");
    match FastlyBackend::builder(&name, format!("{host}:443"))
        .override_host(host)
        .enable_ssl()
        .sni_hostname(host)
        .check_certificate(host)
        .connect_timeout(Duration::from_secs(5))
        .first_byte_timeout(Duration::from_secs(30))
        .finish()
    {
        Ok(b) => Ok(b),
        Err(BackendCreationError::NameInUse) => Ok(FastlyBackend::from_name(&name)?),
        Err(BackendCreationError::Disallowed) => Err(fastly::Error::msg(format!(
            "dynamic backends are not enabled for this service; add a static backend for {host} and name it in the redirect allow list"
        ))),
        Err(e) => Err(fastly::Error::msg(format!("backend for {host}: {e}"))),
    }
}

fn redirect(url: &str) -> Response {
    Response::from_status(StatusCode::FOUND)
        .with_header(header::LOCATION, url)
        .with_header(header::CACHE_CONTROL, "public, max-age=300")
}

// ---------------------------------------------------------------------------

fn content_type(path: &str) -> &'static str {
    if path.ends_with(".zip") {
        "application/zip"
    } else if path.ends_with(".tar.bz2") {
        "application/x-bzip2"
    } else if path.ends_with(".tar.xz") {
        "application/x-xz"
    } else if path.ends_with(".tar") {
        "application/x-tar"
    } else {
        "application/x-gzip"
    }
}

fn text(status: StatusCode, body: &str) -> Response {
    Response::from_status(status)
        .with_header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .with_header(header::CONTENT_LENGTH, body.len().to_string())
        .with_body(Body::from(body))
}

fn html(body: String) -> Response {
    Response::from_status(StatusCode::OK)
        .with_header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .with_header(header::CONTENT_LENGTH, body.len().to_string())
        .with_body(body)
}
