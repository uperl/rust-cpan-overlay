//! What a path in the overlay namespace means: from the catalog when it is
//! required, or from the manifest alone in legacy mode.

use crate::catalog::{self, Availability, Catalog, Header, Withdrawn};
use crate::manifest::{Backends, Manifest};

/// The `catalog_mode` setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogMode {
    /// Only the manifest decides; there is no catalog to read.
    Legacy,
    /// Nothing in the overlay namespace is served without the catalog.
    Required,
}

impl CatalogMode {
    /// Only an explicit `legacy` is legacy mode. If the setting is missing
    /// (`None`), unreadable or unknown the catalog is required, so losing it
    /// can't bring back withdrawn artifacts.
    pub fn from_setting(value: Option<&str>) -> Self {
        match value.map(str::trim) {
            Some("legacy") => CatalogMode::Legacy,
            _ => CatalogMode::Required,
        }
    }
}

/// Load the catalog from a store of settings, given how to read a key. `None`
/// means legacy mode. An error says why the catalog, though required, can't be
/// used.
pub fn load_catalog<E: std::fmt::Display>(
    get: impl Fn(&str) -> Result<Option<String>, E>,
) -> Result<Option<Catalog>, String> {
    let setting = get(catalog::MODE_KEY);
    let mode = CatalogMode::from_setting(setting.as_ref().ok().and_then(|s| s.as_deref()));
    if mode == CatalogMode::Legacy {
        return Ok(None);
    }
    load_required(get).map(Some).map_err(|why| {
        // An overlay that was upgraded without setting it first ends up here.
        let hint = match setting {
            Ok(Some(_)) => return why,
            Ok(None) => "is not set".to_string(),
            Err(e) => format!("can't be read: {e}"),
        };
        format!(
            "{why} ({} {hint}, so the catalog is required)",
            catalog::MODE_KEY
        )
    })
}

/// The current catalog, whatever the mode.
pub(crate) fn load_required<E: std::fmt::Display>(
    get: impl Fn(&str) -> Result<Option<String>, E>,
) -> Result<Catalog, String> {
    let need = |key: &str| match get(key) {
        Ok(Some(value)) => Ok(value),
        Ok(None) => Err(format!("{key} is missing")),
        Err(e) => Err(format!("can't read {key}: {e}")),
    };
    let number = catalog::parse_number(&need(catalog::POINTER_KEY)?).map_err(|e| e.to_string())?;
    let key = catalog::header_key(number);
    let header = Header::from_json(number, &need(&key)?).map_err(|e| format!("{key}: {e}"))?;
    let parts = (0..header.parts)
        .map(|i| need(&catalog::part_key(number, i)))
        .collect::<Result<Vec<_>, _>>()?;
    Catalog::unpack(&header, &parts).map_err(|e| format!("{key}: {e}"))
}

/// Where to look up published artifacts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source<'a> {
    /// [`CatalogMode::Legacy`].
    Legacy,
    /// The catalog that is required.
    Catalog(&'a Catalog),
    /// The catalog is required, but missing, unreadable or invalid. Says why,
    /// for the log.
    Unavailable(String),
}

impl<'a> Source<'a> {
    /// The source for what [`load_catalog`] returned.
    pub fn new(loaded: &'a Result<Option<Catalog>, String>) -> Self {
        match loaded {
            Ok(None) => Source::Legacy,
            Ok(Some(catalog)) => Source::Catalog(catalog),
            Err(why) => Source::Unavailable(why.clone()),
        }
    }
}

/// An archive that can be served.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stored<'a> {
    /// Path relative to `authors/id/`.
    pub path: &'a str,
    pub sha256: &'a str,
    pub size: Option<u64>,
    /// What `backend` is a name in: the catalog's backends, or in legacy mode
    /// the manifest's. Never look it up anywhere else.
    pub backends: &'a Backends,
    pub backend: &'a str,
    pub object: &'a str,
}

impl Stored<'_> {
    /// Checksum line in `sha256sum -c` format, served at `<path>.sha256`.
    pub fn sha256_line(&self) -> String {
        format!("{}  {}\n", self.sha256, file_name(self.path))
    }
}

/// The answer for one path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lookup<'a> {
    Found(Stored<'a>),
    /// 410: it was published, and is deliberately no longer served.
    Withdrawn(&'a Withdrawn),
    /// 404: it was never published.
    NotFound,
    /// 503: it isn't known what to serve. Says why, for the log.
    Unavailable(String),
}

/// Look up an archive by its path relative to `authors/id/`.
///
/// With a catalog, only that says where an artifact is, even if the manifest
/// selects it. The manifest is used to notice that the two don't match, as
/// when one of them hasn't arrived yet. There is never a fallback.
pub fn lookup<'a>(manifest: &'a Manifest, source: &Source<'a>, path: &str) -> Lookup<'a> {
    let selected = manifest.distribution_by_path(path);
    let catalog = match source {
        Source::Legacy => {
            return selected.map_or(Lookup::NotFound, |d| {
                Lookup::Found(Stored {
                    path: &d.path,
                    sha256: &d.sha256,
                    size: d.size,
                    backends: &manifest.backends,
                    backend: &d.backend,
                    object: &d.object,
                })
            });
        }
        Source::Unavailable(why) => return Lookup::Unavailable(why.clone()),
        Source::Catalog(catalog) => *catalog,
    };
    if let Err(why) = same_namespace(manifest, catalog) {
        return Lookup::Unavailable(why);
    }
    let Some(a) = catalog.artifact_by_path(path) else {
        return match selected {
            Some(_) => Lookup::Unavailable(not_in_catalog(path)),
            None => Lookup::NotFound,
        };
    };
    match a.availability() {
        // Whatever the manifest says.
        Some(Availability::Withdrawn(w)) => Lookup::Withdrawn(w),
        Some(Availability::Available { backend, object }) => {
            if selected.is_some_and(|d| d.sha256 != a.sha256) {
                return Lookup::Unavailable(other_digest(path));
            }
            Lookup::Found(Stored {
                path: &a.path,
                sha256: &a.sha256,
                size: a.size,
                backends: &catalog.backends,
                backend,
                object,
            })
        }
        None => Lookup::Unavailable(format!("{path} has no location in the catalog")),
    }
}

/// What `CHECKSUMS` says about an archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Listed<'a> {
    pub path: &'a str,
    pub sha256: &'a str,
    pub size: Option<u64>,
    pub md5: Option<&'a str>,
    pub md5_ungz: Option<&'a str>,
    pub sha256_ungz: Option<&'a str>,
    pub mtime: Option<&'a str>,
}

/// Every archive that can be served. If a release the manifest selects is
/// missing or different the list would be misleading, so that is an error,
/// which says why.
pub(crate) fn list<'a>(
    manifest: &'a Manifest,
    source: &Source<'a>,
) -> Result<Vec<Listed<'a>>, String> {
    let catalog = match source {
        Source::Legacy => {
            return Ok(manifest
                .releases()
                .map(|d| Listed {
                    path: &d.path,
                    sha256: &d.sha256,
                    size: d.size,
                    md5: d.md5.as_deref(),
                    md5_ungz: d.md5_ungz.as_deref(),
                    sha256_ungz: d.sha256_ungz.as_deref(),
                    mtime: d.mtime.as_deref(),
                })
                .collect());
        }
        Source::Unavailable(why) => return Err(why.clone()),
        Source::Catalog(catalog) => *catalog,
    };
    same_namespace(manifest, catalog)?;
    for d in manifest.releases() {
        match catalog.artifact_by_path(&d.path) {
            None => return Err(not_in_catalog(&d.path)),
            Some(a) if a.withdrawn.is_none() && a.sha256 != d.sha256 => {
                return Err(other_digest(&d.path));
            }
            Some(_) => {}
        }
    }
    Ok(catalog
        .artifacts
        .iter()
        .filter(|a| a.withdrawn.is_none())
        .map(|a| Listed {
            path: &a.path,
            sha256: &a.sha256,
            size: a.size,
            md5: a.md5.as_deref(),
            md5_ungz: a.md5_ungz.as_deref(),
            sha256_ungz: a.sha256_ungz.as_deref(),
            mtime: a.mtime.as_deref(),
        })
        .collect())
}

pub(crate) fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn same_namespace(manifest: &Manifest, catalog: &Catalog) -> Result<(), String> {
    if manifest.namespace == catalog.namespace {
        return Ok(());
    }
    Err(format!(
        "the manifest's namespace is {}, but the catalog's is {}",
        manifest.namespace, catalog.namespace
    ))
}

fn not_in_catalog(path: &str) -> String {
    format!("the manifest selects {path}, which is not in the catalog")
}

fn other_digest(path: &str) -> String {
    format!("the manifest and the catalog have different digests for {path}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Route, route};
    use serde_json::{Value, json};
    use std::collections::BTreeMap;

    const ACTIVE: &str = "L/LO/LOCAL/Personal-Tools-0.01.tar.gz";
    const HISTORICAL: &str = "L/LO/LOCAL/Personal-Tools-0.001.tar.gz";
    const WITHDRAWN: &str = "L/LO/LOCAL/Foo-Bar-1.24.0.tar.gz";

    fn manifest_json() -> Value {
        serde_json::from_str(include_str!("../tests/fixtures/manifest.json")).unwrap()
    }

    fn catalog_json() -> Value {
        serde_json::from_str(include_str!("../tests/fixtures/catalog.json")).unwrap()
    }

    fn manifest(v: &Value) -> Manifest {
        Manifest::from_json(&v.to_string()).unwrap()
    }

    fn catalog(v: &Value) -> Catalog {
        Catalog::from_json(&v.to_string()).unwrap()
    }

    fn withdraw(v: &mut Value, i: usize) {
        let a = v["artifacts"][i].as_object_mut().unwrap();
        for field in ["backend", "object", "metadata"] {
            a.remove(field);
        }
        a.insert(
            "withdrawn".into(),
            json!({"date": "2026-12-29", "category": "legal"}),
        );
    }

    /// The object found for a path, or what else the answer is.
    fn outcome<'a>(lookup: &Lookup<'a>) -> &'a str {
        match lookup {
            Lookup::Found(s) => s.object,
            Lookup::Withdrawn(_) => "(withdrawn)",
            Lookup::NotFound => "(not found)",
            Lookup::Unavailable(_) => "(unavailable)",
        }
    }

    #[test]
    fn only_an_explicit_legacy_is_legacy() {
        for legacy in ["legacy", "legacy\n"] {
            assert_eq!(CatalogMode::from_setting(Some(legacy)), CatalogMode::Legacy);
        }
        for other in [None, Some(""), Some("required"), Some("Legacy"), Some("x")] {
            assert_eq!(
                CatalogMode::from_setting(other),
                CatalogMode::Required,
                "{other:?}"
            );
        }
    }

    /// A store with the sample catalog as generation 1.
    fn settings() -> BTreeMap<String, String> {
        let packed = catalog(&catalog_json()).pack(1, None).unwrap();
        BTreeMap::from([
            ("catalog_mode".into(), "required".into()),
            ("catalog".into(), "1".into()),
            (
                "catalog_1".into(),
                serde_json::to_string(&packed.header).unwrap(),
            ),
            ("catalog_1_0".into(), packed.parts[0].clone()),
        ])
    }

    fn load(settings: &BTreeMap<String, String>) -> Result<Option<Catalog>, String> {
        load_catalog(|key| Ok::<_, String>(settings.get(key).cloned()))
    }

    #[test]
    fn loads_the_catalog() {
        let want = catalog(&catalog_json());
        let mut s = settings();
        assert_eq!(load(&s).unwrap().as_ref(), Some(&want));
        // Losing the mode, or getting it wrong, changes nothing.
        s.insert("catalog_mode".into(), "Legacy".into());
        assert_eq!(load(&s).unwrap().as_ref(), Some(&want));
        s.remove("catalog_mode");
        assert_eq!(load(&s).unwrap().as_ref(), Some(&want));
        // Even if there is one, legacy mode doesn't look.
        let only_mode = |key: &str| match key {
            "catalog_mode" => Ok(Some("legacy".to_string())),
            _ => Err(format!("{key} was read")),
        };
        assert_eq!(load_catalog(only_mode).unwrap(), None);
    }

    #[test]
    fn a_catalog_that_cannot_be_loaded_is_unavailable() {
        for (key, value, want) in [
            ("catalog", None, "catalog is missing"),
            ("catalog", Some("x"), "invalid catalog number"),
            ("catalog", Some("2"), "catalog_2 is missing"),
            ("catalog_1", None, "catalog_1 is missing"),
            ("catalog_1", Some("{}"), "missing field"),
            ("catalog_1_0", None, "catalog_1_0 is missing"),
            ("catalog_1_0", Some("{}"), "the header says"),
        ] {
            let mut s = settings();
            match value {
                Some(v) => s.insert(key.into(), v.into()),
                None => s.remove(key),
            };
            let loaded = load(&s);
            let Source::Unavailable(why) = Source::new(&loaded) else {
                panic!("{key} {value:?}: available");
            };
            assert!(why.contains(want), "{why}");
            assert!(!why.contains("catalog_mode"), "{why}");
            // Without the mode it is just as unavailable, and that is said.
            s.remove("catalog_mode");
            let why = load(&s).unwrap_err();
            assert!(why.contains(want), "{why}");
            assert!(why.contains("catalog_mode is not set"), "{why}");
        }
    }

    #[test]
    fn unreadable_settings_are_not_legacy() {
        let s = settings();
        let failing = |bad: &'static str| {
            let s = &s;
            move |key: &str| {
                if key == bad {
                    Err("broken")
                } else {
                    Ok(s.get(key).cloned())
                }
            }
        };
        assert!(load_catalog(failing("catalog_mode")).unwrap().is_some());
        for key in ["catalog", "catalog_1", "catalog_1_0"] {
            let why = load_catalog(failing(key)).unwrap_err();
            assert!(why.contains(&format!("can't read {key}: broken")), "{why}");
        }
        let why = load_catalog(|_| Err::<Option<String>, _>("broken")).unwrap_err();
        assert!(why.contains("catalog_mode can't be read: broken"), "{why}");
    }

    #[test]
    fn legacy_mode_knows_only_the_manifest() {
        let m = manifest(&manifest_json());
        let Lookup::Found(s) = lookup(&m, &Source::Legacy, ACTIVE) else {
            panic!("not found");
        };
        assert_eq!(
            (s.path, s.backend, s.object),
            (ACTIVE, "local-kv", "Personal-Tools-0.01.tar.gz")
        );
        assert_eq!(
            s.sha256_line(),
            format!("{}  Personal-Tools-0.01.tar.gz\n", s.sha256)
        );
        for path in [HISTORICAL, WITHDRAWN] {
            assert_eq!(lookup(&m, &Source::Legacy, path), Lookup::NotFound);
        }
    }

    #[test]
    fn the_catalog_answers_for_every_path() {
        let m = manifest(&manifest_json());
        let c = catalog(&catalog_json());
        let source = Source::Catalog(&c);
        let find = |path| lookup(&m, &source, path);

        assert_eq!(outcome(&find(ACTIVE)), "Personal-Tools-0.01.tar.gz");
        assert_eq!(outcome(&find(HISTORICAL)), "Personal-Tools-0.001.tar.gz");
        assert_eq!(find("L/LO/LOCAL/Nope-1.0.tar.gz"), Lookup::NotFound);
        let Lookup::Withdrawn(w) = find(WITHDRAWN) else {
            panic!("not withdrawn");
        };
        assert_eq!(
            w.to_string(),
            "withdrawn on 2026-12-01 (security): Use 1.24.1 or later"
        );
    }

    #[test]
    fn rollback_does_not_restore_a_withdrawn_artifact() {
        // The manifest still selects it, with a location and maybe even
        // another digest.
        let mut c = catalog_json();
        withdraw(&mut c, 1);
        let c = catalog(&c);
        let source = Source::Catalog(&c);
        let mut m = manifest_json();
        assert_eq!(
            outcome(&lookup(&manifest(&m), &source, ACTIVE)),
            "(withdrawn)"
        );
        let listed = |m: &Value| {
            let m = manifest(m);
            let paths: Vec<_> = list(&m, &source)
                .unwrap()
                .iter()
                .map(|l| l.path.to_string())
                .collect();
            paths
        };
        assert!(!listed(&m).iter().any(|p| p == ACTIVE));
        m["distributions"][1]["sha256"] = "0".repeat(64).into();
        assert_eq!(
            outcome(&lookup(&manifest(&m), &source, ACTIVE)),
            "(withdrawn)"
        );
        assert!(!listed(&m).iter().any(|p| p == ACTIVE));
    }

    #[test]
    fn rollback_does_not_restore_a_retired_location() {
        let mut c = catalog_json();
        c["backends"]["new"] = json!({"type": "http", "base_url": "https://new.example"});
        c["artifacts"][1]["backend"] = "new".into();
        c["artifacts"][1]["object"] = "moved.tar.gz".into();
        let (m, c) = (manifest(&manifest_json()), catalog(&c));
        let source = Source::Catalog(&c);
        let Lookup::Found(s) = lookup(&m, &source, ACTIVE) else {
            panic!("not found");
        };
        assert_eq!((s.backend, s.object), ("new", "moved.tar.gz"));
        // `new` means nothing to the manifest.
        assert!(s.backends.contains_key("new") && !m.backends.contains_key("new"));
    }

    #[test]
    fn a_backend_name_means_what_the_catalog_says() {
        // The manifest has a `local-kv` too, but another one.
        let new = json!({"type": "http", "base_url": "https://new.example/files",
                         "delivery": "redirect",
                         "redirects": {"allow": [{"host": "cdn.example"}]}});
        let mut c = catalog_json();
        c["backends"]["local-kv"] = new.clone();
        let (m, c) = (manifest(&manifest_json()), catalog(&c));
        let backend = |source: &Source, path| {
            let Lookup::Found(s) = lookup(&m, source, path) else {
                panic!("{path} not found");
            };
            assert_eq!(s.backend, "local-kv");
            serde_json::to_value(&s.backends[s.backend]).unwrap()
        };
        for path in [ACTIVE, HISTORICAL] {
            let found = backend(&Source::Catalog(&c), path);
            assert_eq!(found["base_url"], new["base_url"]);
            assert_eq!(found["delivery"], "redirect");
            assert_eq!(found["redirects"]["allow"][0]["host"], "cdn.example");
        }
        assert_eq!(backend(&Source::Legacy, ACTIVE)["type"], "kv");
    }

    #[test]
    fn a_catalog_older_than_the_manifest_is_unavailable() {
        let mut c = catalog_json();
        c["artifacts"].as_array_mut().unwrap().remove(1);
        let (m, c) = (manifest(&manifest_json()), catalog(&c));
        let source = Source::Catalog(&c);
        assert_eq!(outcome(&lookup(&m, &source, ACTIVE)), "(unavailable)");
        assert!(
            list(&m, &source)
                .unwrap_err()
                .contains("not in the catalog")
        );
        // Others don't depend on it.
        assert_eq!(
            outcome(&lookup(&m, &source, HISTORICAL)),
            "Personal-Tools-0.001.tar.gz"
        );
    }

    #[test]
    fn different_digests_are_unavailable() {
        let mut m = manifest_json();
        m["distributions"][1]["sha256"] = "0".repeat(64).into();
        let (m, c) = (manifest(&m), catalog(&catalog_json()));
        let source = Source::Catalog(&c);
        assert_eq!(outcome(&lookup(&m, &source, ACTIVE)), "(unavailable)");
        assert!(list(&m, &source).unwrap_err().contains("different digests"));
    }

    #[test]
    fn different_namespaces_are_unavailable() {
        let mut m = manifest_json();
        m["namespace"] = "OTHER".into();
        m["distributions"] = json!([]);
        let (m, c) = (manifest(&m), catalog(&catalog_json()));
        let source = Source::Catalog(&c);
        for path in ["O/OT/OTHER/Foo-1.0.tar.gz", HISTORICAL] {
            assert_eq!(outcome(&lookup(&m, &source, path)), "(unavailable)");
        }
        assert!(list(&m, &source).unwrap_err().contains("namespace"));
    }

    #[test]
    fn without_the_catalog_nothing_is_served() {
        let m = manifest(&manifest_json());
        let source = Source::Unavailable("no catalog".into());
        for path in [ACTIVE, HISTORICAL, WITHDRAWN, "L/LO/LOCAL/Nope-1.0.tar.gz"] {
            assert_eq!(
                lookup(&m, &source, path),
                Lookup::Unavailable("no catalog".into())
            );
        }
        assert_eq!(list(&m, &source).unwrap_err(), "no catalog");
    }

    #[test]
    fn escaped_plus_in_historical_paths() {
        let mut c = catalog_json();
        c["artifacts"][2]["name"] = "Personal+Tools".into();
        c["artifacts"][2]["path"] = "L/LO/LOCAL/Personal+Tools-0.001.tar.gz".into();
        let (m, c) = (manifest(&manifest_json()), catalog(&c));
        let source = Source::Catalog(&c);
        for plus in ["+", "%2B", "%2b"] {
            let url = format!("/authors/id/L/LO/LOCAL/Personal{plus}Tools-0.001.tar.gz");
            let Route::Archive(path) = route(&m, "GET", &url) else {
                panic!("{url}");
            };
            assert_eq!(
                outcome(&lookup(&m, &source, &path)),
                "Personal-Tools-0.001.tar.gz"
            );
            let Route::Sha256(path) = route(&m, "GET", &format!("{url}.sha256")) else {
                panic!("{url}");
            };
            let Lookup::Found(s) = lookup(&m, &source, &path) else {
                panic!("{url}");
            };
            assert!(s.sha256_line().ends_with("  Personal+Tools-0.001.tar.gz\n"));
        }
    }
}
