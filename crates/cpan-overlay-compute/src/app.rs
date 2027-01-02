//! Fastly Compute adapter: configuration from Config Store, artifacts from
//! HTTP backends or KV, merged index cached in the Fastly cache.

#![deny(clippy::print_stderr)] // See `log!`.

use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use cpan_overlay_core::catalog::Catalog;
use cpan_overlay_core::index::SuppressedPackages;
use cpan_overlay_core::manifest::{ACTIVE_KEY, Backend, Backends, Delivery, Manifest};
use cpan_overlay_core::metacpan::{self, Call, Failure, PerlSearch};
use cpan_overlay_core::mount::PREFIX_KEY;
use cpan_overlay_core::redirect::{self, FollowError, Followed, Hop, Reply, Target, Url};
use cpan_overlay_core::resolve::Names;
use cpan_overlay_core::{
    Lookup, Prefix, Route, Source, Stored, checksums, configure, home, index, load_catalog, lookup,
    origin_url, sha256_hex,
};
use fastly::backend::{Backend as FastlyBackend, BackendCreationError};
use fastly::cache::{core as cache_core, simple as cache};
use fastly::http::{Method, StatusCode, header};
use fastly::{Body, ConfigStore, KVStore, Request, Response};

/// Like `eprintln!`, which writes each piece on its own. Fastly makes a message of each.
macro_rules! log {
    ($($arg:tt)*) => {
        log_line(format!($($arg)*))
    };
}

fn log_line(mut line: String) {
    line.push('\n');
    // There is nowhere else to report a failure.
    let _ = std::io::stderr().write_all(line.as_bytes());
}

/// Config Store holding the manifest and catalog generations.
const CONFIG_STORE: &str = "cpan_overlay";
/// Bump when the cached index representation changes.
const CACHE_FORMAT: &str = "v1";
/// The largest upstream index, about twice that of January 2027 (23 MiB, 278,000 rows).
/// A request that builds it needs up to about 100 of the 128 MiB of memory that Compute has. An
/// instance that runs out of it can't even serve the last-known-good index. See
/// "Memory" in docs/DESIGN.md before changing this.
const INDEX_LIMITS: index::Limits = index::Limits {
    bytes: 48 * 1024 * 1024,
    rows: 600_000,
    affected: 16 * 1024 * 1024,
};
/// The same as it is downloaded, about four times as much as in January 2027.
const MAX_COMPRESSED_INDEX: usize = 10 * 1024 * 1024;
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

/// Whether this request had to build the index.
static INDEX_NEEDED: AtomicBool = AtomicBool::new(false);

struct Config {
    generation: String,
    prefix: Prefix,
    /// With the prefix in `site.public_url`.
    manifest: Manifest,
    /// Identity of the exact manifest bytes and the prefix, so cache keys change
    /// even if a generation name is reused.
    digest: String,
}

const FAVICON: &[u8] = include_bytes!("../../../assets/favicon.ico");

pub fn handle(mut req: Request) -> Response {
    let config = match load_config() {
        Ok(c) => c,
        Err(e) => {
            log!("configuration unavailable: {e}");
            return text(
                StatusCode::SERVICE_UNAVAILABLE,
                "overlay configuration is unavailable\n",
            );
        }
    };
    let head = req.get_method() == Method::HEAD;
    let path = req.get_path().to_string();
    let mut resp = match config
        .prefix
        .route(&config.manifest, req.get_method_str(), &path)
    {
        Route::Home => html(home::render(
            &config.manifest,
            &config.prefix,
            suppressed_packages(&config).as_ref(),
        )),
        Route::Configure => html(configure::render(&config.manifest, &config.prefix)),
        Route::Favicon => serve_favicon(&req),
        // Without the host, which may not be the one that the client knows.
        Route::Mount => {
            let query = req.get_query_str().map(|q| format!("?{q}"));
            redirect(&format!("{path}/{}", query.unwrap_or_default()))
        }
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
        Route::MetaCpan(call) => serve_metacpan(&config, call, &mut req),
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
    if INDEX_NEEDED.load(Ordering::Relaxed) {
        // It is never given back, so this is the most that the request used.
        let used = core::arch::wasm32::memory_size(0) / 16;
        log!("this request, with a new index, used {used} MiB of memory");
    }
    resp
}

/// `path_prefix` and the `active` manifest from the Config Store; see
/// [`Manifest::load`].
fn load_config() -> Result<Config, String> {
    let store =
        ConfigStore::try_open(CONFIG_STORE).map_err(|e| format!("open {CONFIG_STORE}: {e:?}"))?;
    let get = |key: &str| store.try_get(key).map_err(|e| format!("read {key}: {e:?}"));
    let generation = get(ACTIVE_KEY)?.ok_or("no active generation")?;
    let prefix = Prefix::from_setting(get(PREFIX_KEY)?.as_deref())?;
    let (mut manifest, mut json) = Manifest::load(&generation, get)?;
    prefix.complete(&mut manifest);
    // Nothing is added at the root, where the keys stay as they were.
    json.push_str(prefix.as_str());
    Ok(Config {
        generation,
        prefix,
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

/// Where the [`Names`] are, for the catalog and module index in `stored`.
fn names_key(index_key: &str, stored: &metacpan::Stored) -> String {
    format!("{index_key}:names:{}", stored.id)
}

fn last_known_good(key: &str) -> String {
    format!("{key}:last-known-good")
}

fn refresh(config: &Config) -> Duration {
    Duration::from_secs(config.manifest.upstream.refresh_seconds.into())
}

/// A new index, and what goes with it.
struct Built {
    /// `<etag>\n<gzip bytes>`, as it is cached.
    blob: Vec<u8>,
    suppressed: SuppressedPackages,
    /// Their key, and the JSON. Only for the MetaCPAN-compatible API.
    names: Option<(String, Vec<u8>)>,
}

/// Keep what goes with a new index, and all of it for when upstream has an outage.
fn store_built(index_key: &str, built: Built, ttl: Duration) {
    // Kept as long as the index that it is about can be served.
    if !built.suppressed.is_empty() {
        match serde_json::to_vec(&built.suppressed) {
            Ok(json) => store(&suppressed_key(index_key), &json, LAST_KNOWN_GOOD_TTL),
            Err(e) => log!("cannot encode suppressed packages: {e}"),
        }
    }
    if let Some((key, json)) = built.names {
        store(&key, &json, ttl);
        store(&last_known_good(&key), &json, LAST_KNOWN_GOOD_TTL);
    }
    store(
        &last_known_good(index_key),
        &built.blob,
        LAST_KNOWN_GOOD_TTL,
    );
}

fn serve_index(config: &Config, req: &Request, compressed: bool) -> Response {
    let key = index_key(config);
    let ttl = refresh(config);

    let mut rebuilt = None;
    let cached = cache::get_or_set_with(key.clone(), || {
        let stored = config.manifest.metacpan.as_ref().map(|_| read_stored());
        let built = build_index(config, stored.as_ref())?;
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
            log!("merged index unavailable: {e}");
            match cache::get(last_known_good(&key)) {
                Ok(Some(body)) => {
                    log!("serving last-known-good index");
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
        store_built(&key, fresh, ttl);
    }

    let Some(nl) = blob.iter().position(|&b| b == b'\n') else {
        return text(StatusCode::INTERNAL_SERVER_ERROR, "corrupt cached index\n");
    };
    let etag = String::from_utf8_lossy(&blob[..nl]).to_string();
    let gz = &blob[nl + 1..];

    let (etag, content_type) = if compressed {
        (format!("\"{etag}\""), "application/x-gzip")
    } else {
        (format!("\"{etag}-plain\""), "text/plain; charset=utf-8")
    };

    if has_current(req, &etag) {
        return Response::from_status(StatusCode::NOT_MODIFIED).with_header(header::ETAG, etag);
    }
    let mut body = Body::new();
    let len = if compressed {
        body.write_all(gz).map(|()| gz.len() as u64)
    } else {
        // In pieces, as it is large.
        std::io::copy(&mut flate2::read::GzDecoder::new(gz), &mut body)
    };
    let len = match len {
        Ok(len) => len,
        Err(e) => {
            log!("cannot read cached index: {e}");
            return text(StatusCode::INTERNAL_SERVER_ERROR, "corrupt cached index\n");
        }
    };
    Response::from_status(StatusCode::OK)
        .with_header(header::CONTENT_TYPE, content_type)
        .with_header(header::CONTENT_LENGTH, len.to_string())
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

/// With `stored`, this also makes the [`Names`] that belong to it.
fn build_index(config: &Config, stored: Option<&metacpan::Stored>) -> Result<Built, fastly::Error> {
    INDEX_NEEDED.store(true, Ordering::Relaxed);
    let manifest = &config.manifest;
    let name = &manifest.upstream.backend;
    let (_, base_url) = http_backend(manifest, name)
        .ok_or_else(|| fastly::Error::msg("upstream backend is not http"))?;
    let url = format!("{base_url}/modules/02packages.details.txt.gz");
    let resp = fetch(
        &manifest.backends,
        name,
        &Method::GET,
        &url,
        Sent::default(),
    )
    .map_err(|e| fastly::Error::msg(format!("upstream index: {e}")))?;
    if resp.status != 200 {
        return Err(fastly::Error::msg(format!(
            "upstream index {} returned {}",
            resp.url, resp.status
        )));
    }
    let resp = resp.response;
    // Keep peak memory down: drop each stage's input as soon as possible.
    let (text, downloaded) = {
        let mut gz = Vec::new();
        resp.into_body()
            .take(MAX_COMPRESSED_INDEX as u64 + 1)
            .read_to_end(&mut gz)?;
        if gz.len() > MAX_COMPRESSED_INDEX {
            return Err(fastly::Error::msg(format!(
                "upstream index: the download exceeds {MAX_COMPRESSED_INDEX} bytes"
            )));
        }
        (index::decode_index(&gz, INDEX_LIMITS.bytes)?, gz.len())
    };
    let upstream = index::Index::parse_limited(&text, INDEX_LIMITS.rows)?;
    let merged = index::merge_limited(&upstream, manifest, INDEX_LIMITS.affected)?;
    let names = stored.map(|stored| {
        let names = Names::new(&stored.overlay(manifest), &upstream, &merged);
        serde_json::to_vec(&names).map(|json| (names_key(&index_key(config), stored), json))
    });
    let names = names.transpose()?;
    drop(upstream);
    for w in &merged.warnings {
        log!("warning: {w}");
    }
    let gz = merged.to_gz_bytes()?;
    let (bytes, rows) = (text.len(), merged.index.len());
    let suppressed = merged.suppressed_packages;
    drop((merged.index, merged.changes));
    drop(text);
    let mut blob = sha256_hex(&gz).as_bytes()[..32].to_vec();
    blob.push(b'\n');
    blob.extend_from_slice(&gz);
    log!(
        "built the index: {downloaded} bytes downloaded, {bytes} decompressed, {rows} rows, {} bytes \
         compressed",
        gz.len()
    );
    Ok(Built {
        blob,
        suppressed,
        names,
    })
}

fn store(key: &str, blob: &[u8], ttl: Duration) {
    let result: Result<(), fastly::Error> = (|| {
        let mut body = cache_core::insert(key.to_string().into(), ttl).execute()?;
        body.write_all(blob)?;
        body.finish()?;
        Ok(())
    })();
    if let Err(e) = result {
        log!("cannot store {key}: {e}");
    }
}

// ---------------------------------------------------------------------------
// MetaCPAN-compatible API
// ---------------------------------------------------------------------------

/// The catalog and its module index. Whatever is missing is in `problems`.
fn read_stored() -> metacpan::Stored {
    let store = ConfigStore::try_open(CONFIG_STORE);
    metacpan::Stored::load(|key| match &store {
        Ok(store) => store.try_get(key).map_err(|e| format!("{e:?}")),
        Err(e) => Err(format!("open {CONFIG_STORE}: {e:?}")),
    })
}

fn serve_metacpan(config: &Config, call: Call, req: &mut Request) -> Response {
    let answer = match call {
        Call::DownloadUrl(name) => metacpan::query(name, req.get_query_str().unwrap_or_default())
            .and_then(|query| {
                ask_metacpan(config, |manifest, stored, names, ask| {
                    metacpan::download_url(manifest, stored, names, &query, ask)
                })
            }),
        Call::Document(name) => ask_metacpan(config, |manifest, stored, names, ask| {
            metacpan::document(manifest, stored, names, name, ask, read_object)
        }),
        Call::Release { author, name } => ask_metacpan(config, |manifest, stored, names, ask| {
            let release = (author.as_str(), name.as_str());
            metacpan::release(manifest, stored, names, release, ask, read_object)
        }),
        Call::SearchReleases => PerlSearch::parse(req.take_body()).and_then(|search| {
            ask_metacpan(config, |manifest, stored, names, ask| {
                metacpan::search_perl(manifest, stored, names, &search, ask)
            })
        }),
        Call::NoSuchName => Err(Failure::NotFound),
        Call::Unsupported => Err(Failure::Unsupported),
        Call::BadPath => Err(Failure::BadRequest("Invalid path".into())),
    };
    let failure = match answer {
        // As MetaCPAN says it.
        Ok(body) => return json(200, &body).with_header(header::CACHE_CONTROL, "private"),
        Err(failure) => failure,
    };
    if failure.status() >= 502 {
        log!("no answer for {}: {failure}", req.get_path());
    }
    let resp = no_store(json(failure.status(), &failure.json()));
    match failure {
        Failure::Unavailable(_) => resp.with_header(header::RETRY_AFTER, "60"),
        _ => resp,
    }
}

/// Get an answer with what the overlay knows, and a way to ask MetaCPAN.
fn ask_metacpan(
    config: &Config,
    answer: impl FnOnce(
        &Manifest,
        &metacpan::Stored,
        &Names,
        &mut dyn FnMut(&metacpan::Ask) -> Result<metacpan::Reply, String>,
    ) -> Result<String, Failure>,
) -> Result<String, Failure> {
    let unavailable = |why: &str| Err(Failure::Unavailable(why.to_string()));
    let manifest = &config.manifest;
    let Some(api) = &manifest.metacpan else {
        return unavailable("the manifest has no metacpan");
    };
    let Some((backend, base_url)) = http_backend(manifest, &api.backend) else {
        return unavailable("the metacpan backend is not http");
    };
    let stored = read_stored();
    let names = names(config, &stored)?;
    let mut ask = |ask: &metacpan::Ask| {
        let sent = Sent {
            client: None,
            json: Some(ask.body.as_deref()),
        };
        let method = if ask.body.is_some() {
            Method::POST
        } else {
            Method::GET
        };
        let url = format!("{base_url}/{}", ask.path);
        let got = fetch(&manifest.backends, backend, &method, &url, sent);
        let got = got.map_err(|e| e.to_string())?;
        metacpan::Reply::read(got.status, got.response.into_body())
            .map_err(|e| format!("{url}: {e}"))
    };
    answer(manifest, &stored, &names, &mut ask).map_err(|e| match e {
        Failure::Unavailable(why) => {
            Failure::Unavailable([&[why], &stored.problems[..]].concat().join("; "))
        }
        other => other,
    })
}

/// Read a metadata document. The caller has its checksum.
fn read_object(o: &metacpan::Object) -> Result<String, String> {
    let (status, body) = match o.backends.get(o.backend) {
        Some(Backend::Http { base_url, .. }) => {
            let url = origin_url(base_url, o.object, None);
            let got = fetch(o.backends, o.backend, &Method::GET, &url, Sent::default());
            let got = got.map_err(|e| e.to_string())?;
            (got.status, got.response.into_body())
        }
        Some(Backend::Kv { store }) => {
            let open = KVStore::open(store).map_err(|e| format!("KV store {store}: {e:?}"))?;
            let open = open.ok_or_else(|| format!("KV store {store} is not linked"))?;
            let found = open.lookup(o.object);
            let mut found = found.map_err(|e| format!("KV store {store}: {e:?}"))?;
            (200, found.take_body())
        }
        None => return Err(format!("there is no backend {}", o.backend)),
    };
    match status {
        200 => metacpan::Object::read(body),
        other => Err(format!("backend {} returned {other}", o.backend)),
    }
}

/// The names that go with the index, which is built if they aren't cached.
fn names(config: &Config, stored: &metacpan::Stored) -> Result<Names, Failure> {
    let index_key = index_key(config);
    let key = names_key(&index_key, stored);
    let ttl = refresh(config);
    let mut rebuilt = None;
    let cached = cache::get_or_set_with(key.clone(), || {
        let built = build_index(config, Some(stored))?;
        let (_, json) = built.names.clone().unwrap_or_default();
        rebuilt = Some(built);
        Ok(cache::CacheEntry {
            value: json.into(),
            ttl,
        })
    });
    if let Some(built) = rebuilt {
        // A mirror client can use it too.
        store(&index_key, &built.blob, ttl);
        store_built(&index_key, built, ttl);
    }
    let body = match cached {
        Ok(body) => body,
        Err(e) => {
            log!("merged index unavailable: {e}");
            cache::get(last_known_good(&key)).ok().flatten()
        }
    };
    let Some(body) = body else {
        return Err(Failure::Unavailable("there is no merged index".into()));
    };
    serde_json::from_slice(&body.into_bytes())
        .map_err(|e| Failure::Unavailable(format!("cached names: {e}")))
}

fn json(status: u16, body: &str) -> Response {
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    text(status, body).with_header(header::CONTENT_TYPE, "application/json; charset=utf-8")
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
    log!("catalog unavailable: {why}");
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
            log!("KV store {store} is not linked");
            return text(StatusCode::BAD_GATEWAY, "artifact store unavailable\n");
        }
        Err(e) => {
            log!("KV store {store} unavailable: {e:?}");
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
            log!("artifact {} missing from KV store {store}: {e:?}", d.object);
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
    let sent = Sent {
        client: Some(req),
        json: None,
    };
    let fetched = match fetch(backends, backend, req.get_method(), url, sent) {
        Ok(f) => f,
        Err(e) => {
            log!("backend {backend}: {e}");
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
        log!(
            "backend {backend} returned {status} for custom artifact {}",
            fetched.url
        );
        return text(
            StatusCode::BAD_GATEWAY,
            "configured artifact is unavailable\n",
        );
    }
    if fetched.redirects > 0 {
        log!(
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

/// What a request to a backend has, besides its URL.
#[derive(Default, Clone, Copy)]
struct Sent<'a> {
    /// For [`FORWARD_REQUEST_HEADERS`].
    client: Option<&'a Request>,
    /// For an API: that the answer should be JSON, and maybe a body.
    json: Option<Option<&'a str>>,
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
    sent: Sent,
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
        if let Some(client) = sent.client {
            for h in FORWARD_REQUEST_HEADERS {
                if let Some(v) = client.get_header(*h) {
                    out.set_header(*h, v.clone());
                }
            }
        }
        if let Some(body) = sent.json {
            // What asks, but not whose overlay this is.
            let agent = concat!("cpan-overlay/", env!("CARGO_PKG_VERSION"));
            out.set_header(header::USER_AGENT, agent);
            out.set_header(header::ACCEPT, "application/json");
            // Fastly would keep some answers, such as a 404 for a new release.
            out.set_pass(true);
            if let Some(body) = body {
                out.set_header(header::CONTENT_TYPE, "application/json");
                out.set_body(body);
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

/// Whether the client has the representation with this ETag already.
fn has_current(req: &Request, etag: &str) -> bool {
    req.get_header_str(header::IF_NONE_MATCH)
        .is_some_and(|v| v.split(',').any(|t| t.trim() == etag || t.trim() == "*"))
}

fn serve_favicon(req: &Request) -> Response {
    let etag = format!("\"{}\"", &sha256_hex(FAVICON)[..32]);
    let resp = if has_current(req, &etag) {
        Response::from_status(StatusCode::NOT_MODIFIED)
    } else {
        Response::from_status(StatusCode::OK)
            .with_header(header::CONTENT_TYPE, "image/x-icon")
            .with_header(header::CONTENT_LENGTH, FAVICON.len().to_string())
            .with_body(FAVICON)
    };
    // A day, as another version may have another one.
    resp.with_header(header::ETAG, etag)
        .with_header(header::CACHE_CONTROL, "public, max-age=86400")
}

fn html(body: String) -> Response {
    Response::from_status(StatusCode::OK)
        .with_header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .with_header(header::CONTENT_LENGTH, body.len().to_string())
        .with_body(body)
}
