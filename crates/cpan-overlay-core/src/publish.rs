//! What a publisher checks before it changes an overlay, and how the first
//! catalog is made. See sections 4.1 and 9 of `docs/HISTORICAL-ARTIFACTS.md`.
//!
//! Nothing here reads from or writes to Fastly: it works on a copy of the
//! settings, so it can be used before anything is published.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;

use serde::Deserialize;

use crate::catalog::{self, Artifact, CATALOG_VERSION, Catalog};
use crate::manifest::{self, ACTIVE_KEY, Backend, Backends, Distribution, Manifest, Origins};
use crate::published::{self, CatalogMode};
use crate::{Error, archive};

/// A copy of the overlay's Config Store.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settings(BTreeMap<String, String>);

impl Settings {
    /// From the output of `fastly config-store-entry list --json`, or from an
    /// object with all keys and values, as Viceroy uses.
    pub fn from_json(text: &str) -> Result<Self, String> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Format {
            List(Vec<Item>),
            Object(BTreeMap<String, String>),
        }
        #[derive(Deserialize)]
        struct Item {
            item_key: String,
            item_value: String,
            #[serde(default)]
            deleted_at: Option<String>,
        }
        let format = serde_json::from_str(text).map_err(|_| {
            "the settings are neither a list of Config Store entries nor an object with string values"
        })?;
        let mut all = BTreeMap::new();
        match format {
            Format::Object(o) => all = o,
            Format::List(items) => {
                for i in items.into_iter().filter(|i| i.deleted_at.is_none()) {
                    if all.contains_key(&i.item_key) {
                        return Err(format!("the settings have two values for {}", i.item_key));
                    }
                    all.insert(i.item_key, i.item_value);
                }
            }
        }
        Ok(Settings(all))
    }

    fn get(&self, key: &str) -> Result<Option<String>, Infallible> {
        Ok(self.0.get(key).cloned())
    }

    /// The names of all manifest generations.
    fn generations(&self) -> BTreeSet<String> {
        let keys = || self.0.keys().filter_map(|k| k.strip_prefix("manifest_"));
        let mut names = BTreeSet::new();
        let mut parts = BTreeSet::new();
        for key in keys() {
            if let Some(name) = key.strip_suffix("_parts") {
                let n = self.0[&format!("manifest_{key}")].trim().parse();
                parts.insert(key.to_string());
                // No more than there are keys, whatever the number says.
                parts.extend((0..n.unwrap_or(0).min(self.0.len())).map(|i| format!("{name}_{i}")));
                names.insert(name);
            }
        }
        names.extend(keys().filter(|k| !parts.contains(*k)));
        // `_` isn't allowed in a name, so it can only have been a dot.
        names.iter().map(|n| n.replace('_', ".")).collect()
    }
}

/// What an overlay has now.
#[derive(Debug, Clone)]
pub struct State {
    pub mode: CatalogMode,
    /// The generation that is served.
    pub active: String,
    /// All generations, by name.
    pub manifests: BTreeMap<String, Manifest>,
    /// The current catalog, also if the mode is `legacy`.
    pub catalog: Option<Catalog>,
}

impl State {
    /// Load everything, except the generations to `ignore`. A generation that
    /// can't be read is an error, since it may be the only record of a release.
    pub fn load(settings: &Settings, ignore: &[String]) -> Result<Self, Vec<String>> {
        let mut p = Vec::new();
        let get = |key: &str| settings.get(key);
        let Ok(active) = get(ACTIVE_KEY);
        let active = active.unwrap_or_default();
        if active.is_empty() {
            p.push(format!("{ACTIVE_KEY} is missing"));
        }

        let mut names = settings.generations();
        for name in ignore {
            if !names.remove(name) {
                p.push(format!("there is no generation {name:?} to ignore"));
            } else if *name == active {
                p.push(format!("the active generation {name} can't be ignored"));
            }
        }
        let mut manifests = BTreeMap::new();
        for name in names {
            match Manifest::load(&name, get) {
                Ok((manifest, _)) => {
                    manifests.insert(name, manifest);
                }
                Err(e) => p.push(format!("generation {name}: {e}")),
            }
        }
        if p.is_empty() && !manifests.contains_key(&active) {
            p.push(format!("the active generation {active} is missing"));
        }

        let mut catalog = None;
        if settings.0.contains_key(catalog::POINTER_KEY) {
            match published::load_required(get) {
                Ok(c) => catalog = Some(c),
                Err(e) => p.push(e),
            }
        } else if let Some(key) = settings.0.keys().find(|k| {
            k.strip_prefix("catalog_")
                .is_some_and(|n| n.starts_with(|c: char| c.is_ascii_digit()))
        }) {
            p.push(format!(
                "there is {key}, but no {}: it was lost (section 5.1 of the design), \
                 or the first publication was interrupted (section 9.1)",
                catalog::POINTER_KEY
            ));
        }
        let Ok(mode) = get(catalog::MODE_KEY);
        done(p)?;
        Ok(State {
            mode: CatalogMode::from_setting(mode.as_deref()),
            active,
            manifests,
            catalog,
        })
    }

    /// All generations, the active one first and then the newest, as far as
    /// their names tell.
    fn by_preference(&self) -> Vec<(&str, &Manifest)> {
        let mut all: Vec<_> = self
            .manifests
            .iter()
            .map(|(g, m)| (g.as_str(), m))
            .collect();
        all.sort_by_cached_key(|(g, _)| (*g != self.active, Reverse(natural(g))));
        all
    }
}

/// A key that sorts `2026-11-26.10` after `2026-11-26.9`.
fn natural(name: &str) -> Vec<(u64, String)> {
    name.split(['.', '-'])
        .map(|part| (part.parse().unwrap_or(0), part.to_string()))
        .collect()
}

/// A result, and what the user should know about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Backfill {
    pub catalog: Catalog,
    pub notes: Vec<String>,
}

/// Make the first catalog: every release in any manifest generation.
///
/// Where generations disagree about anything that can't be changed later,
/// that is an error. If they only have different locations for the same bytes,
/// the active generation decides, or else the newest one that has the release.
pub fn backfill(state: &State) -> Result<Backfill, Vec<String>> {
    if state.catalog.is_some() {
        return Err(vec![
            "there is a catalog already; only the first one is made from manifests".into(),
        ]);
    }
    let generations = state.by_preference();
    let Some((_, active)) = generations.first() else {
        return Err(vec!["there are no generations".into()]);
    };
    let (mut p, mut notes) = (Vec::new(), Vec::new());
    let mut found: BTreeMap<&str, (&str, &Manifest, Artifact)> = BTreeMap::new();
    for &(generation, manifest) in &generations {
        if manifest.namespace != active.namespace {
            p.push(format!(
                "the namespace is {} in generation {}, but {} in {generation}",
                active.namespace, state.active, manifest.namespace
            ));
            continue;
        }
        for d in manifest.releases() {
            let Some((other, theirs, a)) = found.get_mut(d.path.as_str()) else {
                found.insert(&d.path, (generation, manifest, artifact(d)));
                continue;
            };
            let mut same = true;
            for (field, chosen, value) in [
                ("sha256", &a.sha256, &d.sha256),
                ("name", &a.name, &d.name),
                ("version", &a.version, &d.version),
            ] {
                if chosen != value {
                    same = false;
                    p.push(format!(
                        "{}: {field} is {chosen} in generation {other}, but {value} in {generation}",
                        d.path
                    ));
                }
            }
            if !same {
                continue;
            }
            // The same bytes, so whatever describes them holds for both.
            a.size = a.size.or(d.size);
            for (to, from) in [
                (&mut a.md5, &d.md5),
                (&mut a.md5_ungz, &d.md5_ungz),
                (&mut a.sha256_ungz, &d.sha256_ungz),
                (&mut a.mtime, &d.mtime),
            ] {
                if to.is_none() {
                    to.clone_from(from);
                }
            }
            let chosen = a
                .backend
                .as_deref()
                .zip(a.object.as_deref())
                .and_then(|(b, o)| manifest::place(&theirs.backends, b, o));
            let place = manifest::place(&manifest.backends, &d.backend, &d.object);
            if let (Some(chosen), Some(place)) = (chosen, place)
                && chosen != place
            {
                notes.push(format!(
                    "{}: using {chosen} from generation {other}, not {place} from {generation}",
                    d.path
                ));
            }
        }
    }

    let mut backends = Backends::new();
    for (path, (generation, manifest, a)) in &found {
        let Some(name) = &a.backend else { continue };
        // Its options may have changed, and then the current ones apply.
        let Some((from, backend)) = generations
            .iter()
            .find_map(|(g, m)| Some((g, m.backends.get(name)?)))
        else {
            continue;
        };
        let base = |b: &Backend| match b {
            Backend::Http { base_url, .. } => base_url.trim_end_matches('/').to_string(),
            Backend::Kv { store } => format!("KV store {store}"),
        };
        let (now, then) = (base(backend), base(&manifest.backends[name]));
        if now != then {
            p.push(format!(
                "{path}: backend {name} is {then} in generation {generation}, but {now} in {from}; \
                 the catalog needs another name for one of them"
            ));
        }
        backends.insert(name.clone(), backend.clone());
    }
    done(p)?;

    let catalog = Catalog {
        catalog_version: CATALOG_VERSION,
        namespace: active.namespace.clone(),
        backends,
        retired_backends: Origins::new(),
        artifacts: found.into_values().map(|(_, _, a)| a).collect(),
    };
    catalog.validate().map_err(problems)?;
    let change = Change {
        catalog: Some(&catalog),
        manifest: None,
    };
    let checked = check(state, &change);
    done(checked.problems)?;
    notes.extend(checked.notes);
    Ok(Backfill { catalog, notes })
}

fn artifact(d: &Distribution) -> Artifact {
    Artifact {
        name: d.name.clone(),
        version: d.version.clone(),
        path: d.path.clone(),
        backend: Some(d.backend.clone()),
        object: Some(d.object.clone()),
        sha256: d.sha256.clone(),
        size: d.size,
        md5: d.md5.clone(),
        md5_ungz: d.md5_ungz.clone(),
        sha256_ungz: d.sha256_ungz.clone(),
        mtime: d.mtime.clone(),
        metadata: None,
        withdrawn: None,
    }
}

/// What is about to be published. Both must be valid by themselves.
#[derive(Debug, Clone, Copy, Default)]
pub struct Change<'a> {
    pub catalog: Option<&'a Catalog>,
    /// A new manifest, or an old one to go back to.
    pub manifest: Option<&'a Manifest>,
}

/// The outcome of [`check`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Checked {
    /// Why it must not be published.
    pub problems: Vec<String>,
    /// What it would mean for the other generations.
    pub notes: Vec<String>,
}

/// Check that an overlay may be changed like this. Without a change, check
/// the overlay as it is.
///
/// The catalog is published before the manifest, so a new one also has to
/// match the manifest that is active until then.
pub fn check(state: &State, change: &Change) -> Checked {
    let mut p = Vec::new();
    if let Some(new) = change.catalog {
        if let Some(old) = &state.catalog {
            p.extend(
                new.check_successor(old)
                    .err()
                    .map(problems)
                    .unwrap_or_default(),
            );
        }
        // Whether it fits. The number doesn't matter for that.
        p.extend(new.pack(1, None).err().map(problems).unwrap_or_default());
    }
    let catalog = change.catalog.or(state.catalog.as_ref());
    match (state.mode, catalog) {
        (CatalogMode::Required, None) => p.push(format!(
            "there is no catalog, but {} is not legacy",
            catalog::MODE_KEY
        )),
        (CatalogMode::Legacy, Some(c)) if c.artifacts.iter().any(|a| a.withdrawn.is_some()) => p
            .push(format!(
                "{} is legacy, which would still serve withdrawn artifacts",
                catalog::MODE_KEY
            )),
        _ => {}
    }

    let active = state.manifests.get(&state.active);
    if let Some(active) = active
        && (change.catalog.is_some() || change.manifest.is_none())
    {
        p.extend(
            against_catalog(active, catalog)
                .into_iter()
                .map(|e| format!("active generation {}: {e}", state.active)),
        );
    }
    if let Some(new) = change.manifest {
        p.extend(against_catalog(new, catalog));
        p.extend(against_history(new, state, catalog));
    }

    let mut notes = Vec::new();
    for (generation, manifest) in state.by_preference() {
        if generation == state.active || Some(manifest) == change.manifest {
            continue;
        }
        let mut why = against_catalog(manifest, catalog);
        why.extend(against_history(manifest, state, catalog));
        if !why.is_empty() {
            notes.push(format!(
                "generation {generation} can't be activated again: {}",
                why.join("; ")
            ));
        }
    }
    Checked { problems: p, notes }
}

fn against_catalog(manifest: &Manifest, catalog: Option<&Catalog>) -> Vec<String> {
    catalog
        .and_then(|c| c.check_manifest(manifest).err())
        .map(problems)
        .unwrap_or_default()
}

/// What a manifest may not change compared with the generations there are.
fn against_history(manifest: &Manifest, state: &State, catalog: Option<&Catalog>) -> Vec<String> {
    let mut p = Vec::new();
    let Some(active) = state.manifests.get(&state.active) else {
        return p;
    };
    if manifest.namespace != active.namespace {
        p.push(format!(
            "namespace can't change from {} to {}",
            active.namespace, manifest.namespace
        ));
    }

    // A Fastly backend has the origin that the active manifest gives it. For a
    // name that it doesn't use, an older manifest may still say.
    let new = fastly_backends(manifest, state.mode, &mut p);
    let now = fastly_backends(active, state.mode, &mut Vec::new());
    let old: Vec<Origins> = state
        .manifests
        .values()
        .map(|m| fastly_backends(m, state.mode, &mut Vec::new()))
        .collect();
    for (name, origin) in &new {
        let known: BTreeSet<&String> = match now.get(name) {
            Some(origin) => [origin].into(),
            None => old.iter().filter_map(|o| o.get(name)).collect(),
        };
        // `manifest` can be one of the old ones itself, and then this is
        // about whether it agrees with the active one.
        if let Some(was) = known.first()
            && !known.contains(origin)
        {
            p.push(format!(
                "backend {name} can't change from {was} to {origin}; use a new name"
            ));
        }
    }

    // The catalog knows better, if there is one.
    if catalog.is_none() {
        for d in manifest.releases() {
            for (generation, other) in &state.manifests {
                if let Some(o) = other.distribution_by_path(&d.path)
                    && o.sha256 != d.sha256
                {
                    p.push(format!(
                        "distribution {}: {} has sha256 {}, but {} in generation {generation}",
                        d.name, d.path, d.sha256, o.sha256
                    ));
                }
            }
        }
    }
    p
}

/// The Fastly backends that requests go to because of this manifest: all of
/// them in legacy mode, and otherwise those for the upstream.
fn fastly_backends(manifest: &Manifest, mode: CatalogMode, p: &mut Vec<String>) -> Origins {
    match mode {
        CatalogMode::Legacy => manifest::origins(&manifest.backends, p),
        CatalogMode::Required => manifest::origins(
            manifest.backends.get_key_value(&manifest.upstream.backend),
            p,
        ),
    }
}

/// Compare a stored archive with everything the catalog says about it.
pub fn check_archive(a: &Artifact, bytes: &[u8]) -> Result<(), Vec<String>> {
    let sha256 = crate::sha256_hex(bytes);
    if sha256 != a.sha256 {
        // Then the rest is wrong too.
        return Err(vec![format!(
            "the {} bytes have SHA-256 {sha256}, not {}",
            bytes.len(),
            a.sha256
        )]);
    }
    let info = archive::inspect(published::file_name(&a.path), bytes).map_err(|e| {
        vec![format!(
            "the archive is damaged, though its SHA-256 is right: {e}"
        )]
    })?;
    let mut p = Vec::new();
    if let Some(size) = a.size
        && size != info.size
    {
        p.push(format!("size is {}, not {size}", info.size));
    }
    for (field, want, is) in [
        ("md5", &a.md5, Some(&info.digests.md5)),
        ("md5_ungz", &a.md5_ungz, info.ungz.as_ref().map(|d| &d.md5)),
        (
            "sha256_ungz",
            &a.sha256_ungz,
            info.ungz.as_ref().map(|d| &d.sha256),
        ),
    ] {
        if let (Some(want), Some(is)) = (want, is)
            && want != is
        {
            p.push(format!("{field} is {is}, not {want}"));
        }
    }
    done(p)
}

fn problems(e: Error) -> Vec<String> {
    match e {
        Error::Manifest(p) | Error::Catalog(p) | Error::Merge(p) => p,
        Error::Index(e) => vec![e],
    }
}

fn done(problems: Vec<String>) -> Result<(), Vec<String>> {
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    const FOO: &str = "L/LO/LOCAL/Foo-Bar-1.24.1.tar.gz";

    /// Distribution 0 is Foo-Bar in `github`, 1 is Personal-Tools in a KV store.
    fn manifest() -> Value {
        serde_json::from_str(include_str!("../tests/fixtures/manifest.json")).unwrap()
    }

    fn parsed(v: &Value) -> Manifest {
        Manifest::from_json(&v.to_string()).unwrap()
    }

    /// The manifest with Personal-Tools at another version.
    fn tools(version: &str) -> Value {
        let mut v = manifest();
        let file = format!("Personal-Tools-{version}.tar.gz");
        let d = &mut v["distributions"][1];
        d["version"] = version.into();
        d["path"] = format!("L/LO/LOCAL/{file}").into();
        d["object"] = file.into();
        d["sha256"] = crate::sha256_hex(version.as_bytes()).into();
        v
    }

    fn settings(active: &str, manifests: &[(&str, &Value)]) -> Settings {
        let mut all = BTreeMap::from([
            ("active".to_string(), active.to_string()),
            ("catalog_mode".to_string(), "legacy".to_string()),
        ]);
        for (generation, m) in manifests {
            let key = format!("manifest_{}", generation.replace('.', "_"));
            all.insert(key, m.to_string());
        }
        Settings(all)
    }

    fn state(active: &str, manifests: &[(&str, &Value)]) -> State {
        State::load(&settings(active, manifests), &[]).unwrap()
    }

    /// Add `catalog` as generation 1.
    fn publish(s: &mut Settings, catalog: &Catalog) {
        let packed = catalog.pack(1, None).unwrap();
        s.0.insert("catalog".into(), "1".into());
        let header = serde_json::to_string(&packed.header).unwrap();
        s.0.insert(catalog::header_key(1), header);
        for (i, part) in packed.parts.into_iter().enumerate() {
            s.0.insert(catalog::part_key(1, i), part);
        }
    }

    #[track_caller]
    fn contains(all: &[String], want: &str) {
        assert!(
            all.iter().any(|s| s.contains(want)),
            "missing {want:?} in: {all:#?}"
        );
    }

    #[test]
    fn both_formats_of_settings() {
        let want = Settings(BTreeMap::from([("active".into(), "1".into())]));
        let item = json!({"store_id": "s", "item_key": "active", "item_value": "1",
            "created_at": "2026-12-01T00:00:00Z", "deleted_at": null});
        let mut deleted = item.clone();
        deleted["item_key"] = "old".into();
        deleted["deleted_at"] = "2026-12-01T00:00:00Z".into();
        for v in [json!({"active": "1"}), json!([item, deleted])] {
            assert_eq!(Settings::from_json(&v.to_string()).unwrap(), want);
        }
        let err = Settings::from_json(&json!([item, item]).to_string()).unwrap_err();
        assert!(err.contains("two values for active"), "{err}");
        for bad in ["", "3", r#"{"active": 1}"#, r#"[{"Key": "active"}]"#] {
            Settings::from_json(bad).unwrap_err();
        }
    }

    #[test]
    fn finds_all_generations() {
        let mut s = settings("2026-11-26.1", &[("2026-11-26.1", &tools("0.01"))]);
        // In parts, of which there are more than ten, and under a short name.
        let json = tools("0.02").to_string();
        let parts: Vec<_> = json.as_bytes().chunks(json.len().div_ceil(12)).collect();
        s.0.insert("manifest_b_parts".into(), parts.len().to_string());
        for (i, part) in parts.iter().enumerate() {
            let part = String::from_utf8(part.to_vec()).unwrap();
            s.0.insert(format!("manifest_b_{i}"), part);
        }
        assert!(parts.len() > 10);
        let names: Vec<_> = s.generations().into_iter().collect();
        assert_eq!(names, ["2026-11-26.1", "b"]);
        let state = State::load(&s, &[]).unwrap();
        assert_eq!(state.manifests["b"], parsed(&tools("0.02")));

        s.0.remove("manifest_b_3");
        let err = State::load(&s, &[]).unwrap_err();
        contains(&err, "generation b: missing manifest_b_3");
    }

    #[test]
    fn unreadable_generations_must_be_ignored_explicitly() {
        let mut s = settings("a", &[("a", &manifest())]);
        s.0.insert("manifest_old".into(), "{}".into());
        contains(&State::load(&s, &[]).unwrap_err(), "generation old: ");
        let state = State::load(&s, &["old".into()]).unwrap();
        assert_eq!(state.manifests.len(), 1);

        let err = State::load(&s, &["old".into(), "a".into()]).unwrap_err();
        contains(&err, "active generation a can't be ignored");
        let err = State::load(&s, &["old".into(), "b".into()]).unwrap_err();
        contains(&err, "no generation \"b\" to ignore");

        s.0.remove("manifest_old");
        s.0.insert("active".into(), "b".into());
        contains(
            &State::load(&s, &[]).unwrap_err(),
            "generation b is missing",
        );
        s.0.remove("active");
        contains(&State::load(&s, &[]).unwrap_err(), "active is missing");
    }

    #[test]
    fn a_lost_catalog_pointer_is_not_a_new_overlay() {
        let mut s = settings("a", &[("a", &manifest())]);
        let first = backfill(&State::load(&s, &[]).unwrap()).unwrap().catalog;
        publish(&mut s, &first);
        assert_eq!(State::load(&s, &[]).unwrap().catalog, Some(first));
        s.0.remove("catalog");
        contains(&State::load(&s, &[]).unwrap_err(), "but no catalog");
    }

    #[test]
    fn newest_generations_first() {
        let m = manifest();
        let s = state(
            "2026-11-26.2",
            &[
                ("2026-11-26.2", &m),
                ("2026-11-26.9", &m),
                ("2026-11-26.10", &m),
                ("2026-12-01.1", &m),
            ],
        );
        let names: Vec<_> = s.by_preference().into_iter().map(|(g, _)| g).collect();
        assert_eq!(
            names,
            [
                "2026-11-26.2",
                "2026-12-01.1",
                "2026-11-26.10",
                "2026-11-26.9"
            ]
        );
    }

    #[test]
    fn backfills_every_release() {
        let mut current = tools("0.02");
        current["distributions"].as_array_mut().unwrap().remove(0);
        current["backends"]
            .as_object_mut()
            .unwrap()
            .remove("github");
        let s = state("2", &[("1", &tools("0.01")), ("2", &current)]);
        let Backfill { catalog, notes } = backfill(&s).unwrap();
        assert_eq!(notes, [""; 0]);
        let paths: Vec<_> = catalog.artifacts.iter().map(|a| &a.path).collect();
        assert_eq!(
            paths,
            [
                FOO,
                "L/LO/LOCAL/Personal-Tools-0.01.tar.gz",
                "L/LO/LOCAL/Personal-Tools-0.02.tar.gz"
            ]
        );
        // Only what they need, so not `cpan`.
        let backends: Vec<_> = catalog.backends.keys().collect();
        assert_eq!(backends, ["github", "local-kv"]);
        for m in s.manifests.values() {
            catalog.check_manifest(m).unwrap();
        }

        let mut s = settings("2", &[("2", &current)]);
        publish(&mut s, &catalog);
        let err = backfill(&State::load(&s, &[]).unwrap()).unwrap_err();
        contains(&err, "there is a catalog already");
    }

    #[test]
    fn backfill_stops_on_conflicts() {
        let conflict = |change: &dyn Fn(&mut Value)| {
            let mut old = manifest();
            change(&mut old);
            backfill(&state("2", &[("1", &old), ("2", &manifest())])).unwrap_err()
        };
        let err = conflict(&|m| m["distributions"][0]["sha256"] = "0".repeat(64).into());
        contains(&err, "in generation 2, but 0000");
        let err = conflict(&|m| {
            m["namespace"] = "OTHER".into();
            m["distributions"] = json!([]);
        });
        contains(&err, "LOCAL in generation 2, but OTHER in 1");
        // Two files in one place.
        let err = conflict(&|m| {
            m["distributions"][1] = tools("0.001")["distributions"][1].clone();
            m["distributions"][1]["object"] = "Personal-Tools-0.01.tar.gz".into();
        });
        contains(&err, "also listed with another SHA-256");
        // A release that is only at the former place of a backend.
        for (backend, field, value) in [
            ("github", "base_url", "https://old.example"),
            ("github", "base_url", "https://github.com/example"),
            ("local-kv", "store", "old"),
        ] {
            let err = conflict(&|m| {
                m["backends"][backend][field] = value.into();
                for d in m["distributions"].as_array_mut().unwrap() {
                    d["version"] = "1.0".into();
                    d["path"] =
                        format!("L/LO/LOCAL/{}-1.0.tar.gz", d["name"].as_str().unwrap()).into();
                }
            });
            contains(&err, "the catalog needs another name for one of them");
        }
    }

    #[test]
    fn backfill_prefers_the_active_location() {
        let mut moved = manifest();
        moved["distributions"][0]["object"] = "new".into();
        moved["distributions"][0]
            .as_object_mut()
            .unwrap()
            .remove("size");
        moved["distributions"][0]["md5"] = "0".repeat(32).into();
        let foo = |active: &str| {
            let s = state(active, &[("1", &manifest()), ("2", &moved)]);
            let Backfill { catalog, notes } = backfill(&s).unwrap();
            assert_eq!(notes.len(), 1, "{notes:?}");
            contains(&notes, &format!("from generation {active}, not"));
            catalog.artifact_by_path(FOO).unwrap().clone()
        };
        let a = foo("2");
        assert_eq!(a.object.as_deref(), Some("new"));
        // Known from the other one.
        assert_eq!(a.size, Some(1234));
        let a = foo("1");
        assert!(a.object.unwrap().starts_with("example/"));
        assert_eq!(a.md5, Some("0".repeat(32)));
    }

    #[test]
    fn backends_in_a_backfill_have_the_current_options() {
        let mut old = manifest();
        old["backends"]["github"]["delivery"] = "proxy".into();
        let mut current = manifest();
        current["distributions"].as_array_mut().unwrap().remove(0);
        let s = state("2", &[("1", &old), ("2", &current)]);
        assert_eq!(
            backfill(&s).unwrap().catalog.backends["github"],
            parsed(&current).backends["github"]
        );
    }

    fn check_manifest(s: &State, m: &Value) -> Checked {
        let m = parsed(m);
        let manifest = Some(&m);
        check(
            s,
            &Change {
                manifest,
                ..Change::default()
            },
        )
    }

    #[test]
    fn a_manifest_without_a_catalog() {
        let s = state("2", &[("1", &tools("0.01")), ("2", &tools("0.02"))]);
        assert_eq!(check(&s, &Change::default()), Checked::default());
        assert_eq!(check_manifest(&s, &tools("0.03")), Checked::default());
        assert_eq!(check_manifest(&s, &tools("0.01")), Checked::default());

        // A path that only an older generation has.
        let mut m = tools("0.01");
        m["distributions"][1]["sha256"] = "0".repeat(64).into();
        contains(&check_manifest(&s, &m).problems, "in generation 1");

        let mut m = manifest();
        m["namespace"] = "OTHER".into();
        m["distributions"] = json!([]);
        contains(&check_manifest(&s, &m).problems, "can't change from LOCAL");
    }

    #[test]
    fn a_manifest_keeps_the_origins_of_backends() {
        let upstream = |name: &str, url: &str| {
            let mut m = manifest();
            m["upstream"]["backend"] = name.into();
            m["backends"].as_object_mut().unwrap().remove("cpan");
            m["backends"][name] = json!({"type": "http", "base_url": url});
            m
        };
        let first = upstream("cpan", "https://cpan.metacpan.org");
        let second = upstream("mirror", "https://mirror.example");
        let reused = upstream("cpan", "https://www.cpan.org");

        let s = state("1", &[("1", &first)]);
        let want =
            "backend cpan can't change from https://cpan.metacpan.org to https://www.cpan.org";
        contains(&check_manifest(&s, &reused).problems, want);
        assert_eq!(check_manifest(&s, &second), Checked::default());
        // Also when the active generation doesn't use it.
        let s = state("2", &[("1", &first), ("2", &second)]);
        contains(&check_manifest(&s, &reused).problems, want);
        assert_eq!(check_manifest(&s, &first), Checked::default());

        // If it did change, the active generation is right.
        let s = state("3", &[("1", &first), ("3", &reused)]);
        assert_eq!(check_manifest(&s, &reused).problems, [""; 0]);
        contains(&check_manifest(&s, &first).problems, "backend cpan can't");
        contains(
            &check(&s, &Change::default()).notes,
            "generation 1 can't be activated again: backend cpan can't change",
        );

        // The static backends of redirects are included.
        let redirect = |host: &str| {
            let mut m = manifest();
            m["backends"]["cpan"]["redirects"] =
                json!({"allow": [{"host": host, "backend": "assets"}]});
            m
        };
        let s = state("1", &[("1", &redirect("a.example"))]);
        contains(
            &check_manifest(&s, &redirect("b.example")).problems,
            "backend assets can't change",
        );
    }

    #[test]
    fn with_a_catalog_only_upstream_backends_of_manifests_count() {
        let mut s = settings("1", &[("1", &manifest())]);
        let first = backfill(&State::load(&s, &[]).unwrap()).unwrap().catalog;
        publish(&mut s, &first);
        let mut m = manifest();
        m["backends"]["github"]["base_url"] = "https://new.example".into();
        let legacy = State::load(&s, &[]).unwrap();
        contains(&check_manifest(&legacy, &m).problems, "backend github");
        s.0.insert("catalog_mode".into(), "required".into());
        let required = State::load(&s, &[]).unwrap();
        assert_eq!(check_manifest(&required, &m), Checked::default());
    }

    #[test]
    fn changes_with_a_catalog() {
        let mut s = settings("2", &[("1", &tools("0.01")), ("2", &tools("0.02"))]);
        contains(
            &{
                let mut s = s.clone();
                s.0.remove("catalog_mode");
                check(&State::load(&s, &[]).unwrap(), &Change::default()).problems
            },
            "there is no catalog, but catalog_mode is not legacy",
        );
        let first = backfill(&State::load(&s, &[]).unwrap()).unwrap().catalog;
        publish(&mut s, &first);
        s.0.insert("catalog_mode".into(), "required".into());
        let s = State::load(&s, &[]).unwrap();
        assert_eq!(check(&s, &Change::default()), Checked::default());

        // A new release needs a new catalog, but not the other way round.
        let new = tools("0.03");
        contains(&check_manifest(&s, &new).problems, "0.03.tar.gz is not in");
        let mut second = first.clone();
        second
            .artifacts
            .push(artifact(parsed(&new).releases().nth(1).unwrap()));
        let (catalog, m) = (Some(&second), parsed(&new));
        let manifest = None;
        assert_eq!(check(&s, &Change { catalog, manifest }), Checked::default());
        let manifest = Some(&m);
        assert_eq!(check(&s, &Change { catalog, manifest }), Checked::default());

        // A catalog without the old releases.
        let mut lost = second.clone();
        lost.artifacts.remove(1);
        let catalog = Some(&lost);
        let problems = check(&s, &Change { catalog, manifest }).problems;
        contains(
            &problems,
            "0.01.tar.gz: a published artifact can't be removed",
        );

        // Withdraw what is not active, which affects a rollback, and what is.
        let withdraw = |i: usize| {
            let mut c = second.clone();
            let a = &mut c.artifacts[i];
            (a.backend, a.object) = (None, None);
            a.withdrawn = Some(catalog::Withdrawn {
                date: "2026-12-29".into(),
                category: catalog::Category::Other,
                note: None,
            });
            c
        };
        let old = withdraw(1);
        let catalog = Some(&old);
        let checked = check(&s, &Change { catalog, manifest });
        assert_eq!(checked.problems, [""; 0]);
        contains(&checked.notes, "generation 1 can't be activated again");
        let rollback = &s.manifests["1"];
        let manifest = Some(rollback);
        contains(
            &check(&s, &Change { catalog, manifest }).problems,
            "0.01.tar.gz is withdrawn",
        );
        // The new manifest doesn't select it, but the active one still does.
        let current = withdraw(2);
        let catalog = Some(&current);
        let manifest = Some(&m);
        contains(
            &check(&s, &Change { catalog, manifest }).problems,
            "active generation 2: distribution Personal-Tools",
        );

        let mut legacy = s.clone();
        legacy.mode = CatalogMode::Legacy;
        let catalog = Some(&old);
        contains(
            &check(&legacy, &Change { catalog, manifest }).problems,
            "still serve withdrawn artifacts",
        );
    }

    #[test]
    fn a_manifest_can_replace_a_broken_one() {
        // The active generation selects something that isn't in the catalog.
        let mut s = settings("1", &[("1", &tools("0.01"))]);
        let first = backfill(&State::load(&s, &[]).unwrap()).unwrap().catalog;
        publish(&mut s, &first);
        s.0.insert("manifest_2".into(), tools("0.02").to_string());
        s.0.insert("active".into(), "2".into());
        let s = State::load(&s, &[]).unwrap();
        contains(
            &check(&s, &Change::default()).problems,
            "active generation 2",
        );
        assert_eq!(check_manifest(&s, &tools("0.01")).problems, [""; 0]);
    }

    #[test]
    fn stored_archives() {
        let bytes = include_bytes!("../tests/fixtures/checksums/Personal-Tools-0.01.tar.gz");
        let info = archive::inspect("x.tar.gz", bytes).unwrap();
        let ungz = info.ungz.unwrap();
        let mut a = artifact(parsed(&manifest()).releases().nth(1).unwrap());
        a.sha256 = info.digests.sha256;
        a.md5 = None;
        check_archive(&a, bytes).unwrap();
        a.size = Some(info.size);
        a.md5 = Some(info.digests.md5);
        a.md5_ungz = Some(ungz.md5);
        a.sha256_ungz = Some(ungz.sha256);
        check_archive(&a, bytes).unwrap();

        contains(&check_archive(&a, b"404").unwrap_err(), "the 3 bytes have");
        for field in ["size", "md5", "md5_ungz", "sha256_ungz"] {
            let mut a = a.clone();
            match field {
                "size" => a.size = Some(1),
                "md5" => a.md5 = Some("0".into()),
                "md5_ungz" => a.md5_ungz = Some("0".into()),
                _ => a.sha256_ungz = Some("0".into()),
            }
            let err = check_archive(&a, bytes).unwrap_err();
            assert_eq!(err.len(), 1);
            assert!(err[0].starts_with(&format!("{field} is ")), "{err:?}");
        }
        a.sha256 = crate::sha256_hex(b"not gzip");
        contains(&check_archive(&a, b"not gzip").unwrap_err(), "is damaged");
    }
}
