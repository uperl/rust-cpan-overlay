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
use crate::manifest::{self, ACTIVE_KEY, Backend, Backends, Distribution, Kind, Manifest, Origins};
use crate::modules::{self, Modules};
use crate::mount::{self, Prefix};
use crate::published::{self, CatalogMode};
use crate::release::Document;
use crate::{Error, archive};

/// A copy of the overlay's Config Store.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settings(pub(crate) BTreeMap<String, String>);

impl Settings {
    /// From the output of `fastly config-store-entry list --json`, or from an
    /// object with all keys and values, as Viceroy uses.
    pub fn from_json(text: &str) -> Result<Self, String> {
        #[derive(Deserialize)]
        struct Object(#[serde(deserialize_with = "unique_settings")] BTreeMap<String, String>);
        #[derive(Deserialize)]
        struct Item {
            item_key: String,
            item_value: String,
            #[serde(default)]
            deleted_at: Option<String>,
        }
        if !text.trim_start().starts_with('[') {
            return match serde_json::from_str(text) {
                Ok(Object(all)) => Ok(Settings(all)),
                Err(e) => Err(format!("not an object with settings: {e}")),
            };
        }
        let items: Vec<Item> = serde_json::from_str(text)
            .map_err(|e| format!("not a list of Config Store entries: {e}"))?;
        let mut all = BTreeMap::new();
        for i in items.into_iter().filter(|i| i.deleted_at.is_none()) {
            if all.contains_key(&i.item_key) {
                return Err(format!("duplicate setting {:?}", i.item_key));
            }
            all.insert(i.item_key, i.item_value);
        }
        Ok(Settings(all))
    }

    pub fn to_json(&self) -> String {
        serde_json::Value::from_iter(self.0.clone()).to_string()
    }

    pub fn get(&self, key: &str) -> Result<Option<String>, Infallible> {
        Ok(self.0.get(key).cloned())
    }

    /// The names of all manifest generations.
    pub(crate) fn generations(&self) -> BTreeSet<String> {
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

fn unique_settings<'de, D: serde::Deserializer<'de>>(
    de: D,
) -> Result<BTreeMap<String, String>, D::Error> {
    manifest::unique(de, "setting")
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
    /// The number of the catalog, or 0.
    pub(crate) number: u32,
    /// The module indexes that can be read, of this catalog and earlier ones.
    pub(crate) modules: BTreeMap<u32, Modules>,
    /// Every key in the Config Store, also of generations that are ignored.
    keys: BTreeSet<String>,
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

        let (mut catalog, mut number) = (None, 0);
        if let Some(pointer) = settings.0.get(catalog::POINTER_KEY) {
            number = catalog::parse_number(pointer).unwrap_or_default();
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
                 or the first publication was interrupted and can be resumed (section 9.1)",
                catalog::POINTER_KEY
            ));
        }
        // They are derived, so a damaged one is as good as none. One with a higher
        // number was left by an interrupted publication.
        let numbers: BTreeSet<u32> = settings
            .0
            .keys()
            .filter_map(|k| modules::numbered(k))
            .filter(|n| (1..=number).contains(n))
            .collect();
        let modules = numbers
            .into_iter()
            .filter_map(|n| Some((n, Modules::load(n, get).ok()??)))
            .collect();
        let Ok(mode) = get(catalog::MODE_KEY);
        // The overlay is a 503 with an invalid one.
        let Ok(prefix) = get(mount::PREFIX_KEY);
        p.extend(Prefix::from_setting(prefix.as_deref()).err());
        done(p)?;
        Ok(State {
            mode: CatalogMode::from_setting(mode.as_deref()),
            active,
            manifests,
            catalog,
            number,
            modules,
            keys: settings.0.keys().cloned().collect(),
        })
    }

    /// The Fastly backends that requests go to because of `manifest`: those
    /// for the upstream, and also those for artifacts unless the catalog has
    /// taken over.
    fn fastly_backends(&self, manifest: &Manifest) -> Origins {
        let p = &mut Vec::new(); // A valid manifest has no conflicts.
        if self.mode == CatalogMode::Legacy || self.catalog.is_none() {
            manifest::origins(&manifest.backends, p)
        } else {
            let upstream = manifest.backends.get_key_value(&manifest.upstream.backend);
            manifest::origins(upstream, p)
        }
    }

    /// Whether the generations contradict that a Fastly backend has this
    /// origin. If the active one uses it, that is right. Otherwise an older one
    /// may still say.
    fn check_origin(&self, name: &str, origin: &String) -> Result<(), String> {
        let in_active = self
            .manifests
            .get(&self.active)
            .and_then(|m| self.fastly_backends(m).remove(name));
        let known: BTreeSet<String> = match in_active {
            Some(origin) => [origin].into(),
            None => self
                .manifests
                .values()
                .filter_map(|m| self.fastly_backends(m).remove(name))
                .collect(),
        };
        match known.first() {
            Some(was) if !known.contains(origin) => Err(format!(
                "backend {name} can't change from {was} to {origin}; use a new name"
            )),
            _ => Ok(()),
        }
    }

    /// How many entries the Config Store needs while `change` is published.
    /// Until everything has propagated, nothing is deleted.
    fn entries(&self, change: &Change, modules: Option<&Modules>) -> usize {
        let mut keys = self.keys.clone();
        if let Some(packed) = change.catalog.and_then(|c| c.pack(1, None).ok()) {
            let number = self.number.saturating_add(1);
            keys.insert(catalog::MODE_KEY.into());
            keys.insert(catalog::POINTER_KEY.into());
            keys.insert(catalog::header_key(number));
            keys.extend((0..packed.parts.len()).map(|i| catalog::part_key(number, i)));
        }
        if let Some(modules) = modules {
            let entries = modules.entries(self.number.saturating_add(1), 0..0);
            keys.extend(entries.into_iter().map(|(key, _)| key));
        }
        // As if the name were new, even if some of it is there already.
        keys.len()
            + change
                .manifest_json
                .map_or(0, |json| manifest_entries("", json).len())
    }

    /// The module index of the current catalog, if there is one that fits.
    pub fn index(&self) -> Option<&Modules> {
        let index = self.modules.get(&self.number)?;
        index.check_complete(self.catalog.as_ref()?).ok()?;
        Some(index)
    }

    /// What says what releases provide, the most reliable first. An index comes
    /// before the generations that aren't active, because it can be corrected.
    pub(crate) fn sources<'a>(
        &'a self,
        manifest: Option<&'a Manifest>,
    ) -> Vec<modules::Source<'a>> {
        let mut generations = self.by_preference().into_iter().map(|(_, m)| m);
        let active = generations.next();
        manifest
            .into_iter()
            .chain(active)
            .map(modules::Source::Manifest)
            .chain(self.modules.values().rev().map(modules::Source::Index))
            .chain(generations.map(modules::Source::Manifest))
            .collect()
    }

    /// What is known about a release. The other generations don't count: these may
    /// have been corrected since.
    fn known(&self, a: &Artifact) -> Option<(Kind, &modules::Provides)> {
        let active = self.manifests.get(&self.active);
        let indexes = self.modules.values().rev().map(modules::Source::Index);
        active
            .map(modules::Source::Manifest)
            .into_iter()
            .chain(indexes)
            .find_map(|s| s.get(a))
    }

    /// Whether that is known to agree with the release's metadata document. An older
    /// tool doesn't compare them, neither for a manifest nor for a new document.
    fn is_checked(&self, a: &Artifact) -> bool {
        let mut indexes = self.modules.values().rev();
        indexes
            .find(|m| m.get(a).is_some())
            .is_some_and(|m| m.is_checked(a) && m.get(a) == self.known(a))
    }

    /// Whether the catalog doesn't have this metadata document yet.
    fn is_new_document(&self, a: &Artifact) -> bool {
        let old = self.catalog.as_ref();
        let old = old.and_then(|c| c.artifact_by_path(&a.path));
        a.metadata.is_some() && old.is_none_or(|old| old.metadata != a.metadata)
    }

    /// Whether `manifest` says something else about a release than what is known.
    fn is_redescribed(&self, a: &Artifact, manifest: Option<&Manifest>) -> bool {
        let says = manifest.and_then(|m| modules::Source::Manifest(m).get(a));
        says.is_some() && says != self.known(a)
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
        moved: false,
        artifacts: found.into_values().map(|(_, _, a)| a).collect(),
    };
    catalog.validate().map_err(problems)?;
    let change = Change {
        catalog: Some(&catalog),
        ..Change::default()
    };
    let checked = check_rules(state, &change);
    done(checked.problems)?;
    notes.extend(checked.notes);
    // Not an error here: the generations that make it too full may be deleted,
    // but only now that their releases are known.
    notes.extend(check_entries(checked.entries, state));
    Ok(Backfill { catalog, notes })
}

/// A catalog with the releases of a manifest that it didn't have.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Extension {
    pub catalog: Catalog,
    /// The paths that were added, in the order of the manifest.
    pub added: Vec<String>,
    pub notes: Vec<String>,
}

/// Add the releases of `manifest` that `catalog` lacks, or `None` if it has them
/// all. What it has already stays as it is, right or not: [`check`] compares that.
/// The result is always the same, so that a publication of it can be resumed.
pub fn extend(catalog: &Catalog, manifest: &Manifest) -> Result<Option<Extension>, Vec<String>> {
    let mut new = catalog.clone();
    let (mut p, mut added) = (Vec::new(), Vec::new());
    let mut notes = BTreeSet::new();
    for d in manifest.releases() {
        if catalog.artifact_by_path(&d.path).is_some() {
            continue;
        }
        let place = |backends| manifest::place(backends, &d.backend, &d.object);
        // Always there in a valid manifest.
        if let Some(theirs) = manifest.backends.get(&d.backend) {
            match new.backends.get(&d.backend) {
                None => {
                    new.backends.insert(d.backend.clone(), theirs.clone());
                }
                Some(ours) if place(&new.backends) != place(&manifest.backends) => {
                    p.push(format!(
                        "{}: backend {} is {} in the manifest, but {} in the catalog; use \
                         another name",
                        d.path,
                        d.backend,
                        base(theirs),
                        base(ours)
                    ));
                }
                Some(ours) if ours != theirs => {
                    notes.insert(format!(
                        "backend {} has other options in the manifest than in the catalog, \
                         which are the ones that apply",
                        d.backend
                    ));
                }
                Some(_) => {}
            }
        }
        new.artifacts.push(artifact(d));
        added.push(d.path.clone());
    }
    done(p)?;
    if added.is_empty() {
        return Ok(None);
    }
    new.validate().map_err(problems)?;
    Ok(Some(Extension {
        catalog: new,
        added,
        notes: notes.into_iter().collect(),
    }))
}

/// What a backend refers to, to compare and to show.
fn base(backend: &Backend) -> String {
    match backend {
        Backend::Http { base_url, .. } => base_url.trim_end_matches('/').to_string(),
        Backend::Kv { store } => format!("KV store {store}"),
    }
}

pub(crate) fn artifact(d: &Distribution) -> Artifact {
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
    /// The text of a new manifest as it will be stored. `None` for one that is
    /// in the Config Store already.
    pub manifest_json: Option<&'a str>,
    /// Metadata documents that the catalog refers to: those that
    /// [`documents_needed`] says, as far as they can be read.
    pub documents: &'a [Document],
}

/// The text of a manifest in the form in which it is stored: without white space,
/// and in ASCII, so that it can be split anywhere.
pub fn compact_manifest(text: &str) -> Result<String, Error> {
    Manifest::from_json(text)?;
    let v: serde_json::Value =
        serde_json::from_str(text).map_err(|e| Error::Manifest(vec![e.to_string()]))?;
    Ok(catalog::to_ascii(&v.to_string()))
}

/// The settings that store a [compact](compact_manifest) manifest. If there are
/// several, the first one claims the name.
pub(crate) fn manifest_entries(generation: &str, json: &str) -> Vec<(String, String)> {
    let key = manifest::generation_key(generation);
    let chars: Vec<char> = json.chars().collect();
    if chars.len() <= catalog::MAX_PART_LEN {
        return vec![(key, json.to_string())];
    }
    let parts = chars.chunks(catalog::MAX_PART_LEN);
    let mut all = vec![(format!("{key}_parts"), parts.len().to_string())];
    all.extend(
        parts
            .enumerate()
            .map(|(i, part)| (format!("{key}_{i}"), part.iter().collect())),
    );
    all
}

/// The outcome of [`check`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Checked {
    /// Why it must not be published.
    pub problems: Vec<String>,
    /// What it would mean for the other generations.
    pub notes: Vec<String>,
    /// How many entries the Config Store has while this is published, of
    /// [`catalog::MAX_ENTRIES`].
    pub entries: usize,
    /// The module index of the new catalog, if there is a new one, and enough is
    /// known.
    pub modules: Option<Modules>,
}

/// Check that an overlay may be changed like this. Without a change, check
/// the overlay as it is.
///
/// The catalog is published before the manifest, so a new one also has to
/// match the manifest that is active until then.
pub fn check(state: &State, change: &Change) -> Checked {
    let mut checked = check_rules(state, change);
    checked
        .problems
        .extend(check_entries(checked.entries, state));
    checked
}

fn check_entries(entries: usize, state: &State) -> Option<String> {
    (entries > catalog::MAX_ENTRIES).then(|| {
        format!(
            "publishing this needs {entries} Config Store entries, {} more than now, but the \
             limit is {}; first delete old generations (and keep a copy)",
            entries - state.keys.len(),
            catalog::MAX_ENTRIES
        )
    })
}

/// The artifacts whose metadata documents have to be read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DocumentsNeeded {
    /// With a new document, or one that the new manifest may contradict. They have
    /// to agree, because a document can't be corrected.
    pub must_agree: Vec<Artifact>,
    /// That may not agree with what is known. Only the module index needs these, and
    /// there is none without them.
    pub for_index: Vec<Artifact>,
}

pub fn documents_needed(state: &State, change: &Change) -> DocumentsNeeded {
    let catalog = change.catalog.or(state.catalog.as_ref());
    let artifacts = catalog.map_or(&[][..], |c| &c.artifacts);
    let mut needed = DocumentsNeeded::default();
    for a in artifacts.iter().filter(|a| a.metadata.is_some()) {
        if state.is_new_document(a) || state.is_redescribed(a, change.manifest) {
            needed.must_agree.push(a.clone());
        } else if change.catalog.is_some() && !state.is_checked(a) {
            needed.for_index.push(a.clone());
        }
    }
    needed
}

/// Whether documents describe releases as these manifests do.
pub(crate) fn against_documents<'a>(
    documents: &[&Document],
    manifests: impl IntoIterator<Item = &'a Manifest>,
) -> Vec<String> {
    let mut p = Vec::new();
    for m in manifests {
        for doc in documents {
            if let Some(d) = m.distribution_by_path(&doc.path)
                && d.sha256 == doc.sha256
                && (d.kind, &d.provides) != (doc.kind, &doc.provides)
            {
                p.push(format!(
                    "{}: its metadata document has another kind or other packages than the \
                     manifest",
                    doc.path
                ));
            }
        }
    }
    p.dedup();
    p
}

/// The module index of a new catalog, or why there can't be one, which is no reason
/// not to publish: only lookups by module need it.
fn new_index(state: &State, change: &Change) -> Option<Result<Modules, String>> {
    let catalog = change.catalog?;
    // An index without these could be wrong, and then the next one would be too.
    let needed = documents_needed(state, change);
    let needed = needed.must_agree.iter().chain(&needed.for_index);
    let unread: Vec<String> = needed
        .filter(|a| {
            let read = |d: &Document| d.path == a.path && d.sha256 == a.sha256;
            !change.documents.iter().any(read)
        })
        .map(|a| a.path.clone())
        .collect();
    if !unread.is_empty() {
        return Some(Err(format!(
            "it isn't certain without their metadata documents what these provide: {}",
            some_of(&unread)
        )));
    }
    let documents = change.documents.iter().map(modules::Source::Document);
    let sources: Vec<_> = documents.chain(state.sources(change.manifest)).collect();
    let why = match Modules::collect(catalog, &sources) {
        Ok(index) => {
            if state.entries(change, Some(&index)) <= catalog::MAX_ENTRIES {
                return Some(Ok(index));
            }
            "it doesn't fit into the Config Store".to_string()
        }
        Err(missing) => format!("it isn't known what these provide: {}", some_of(&missing)),
    };
    Some(Err(why))
}

/// The first few, for a message.
fn some_of(paths: &[String]) -> String {
    let some = paths[..paths.len().min(5)].join(", ");
    match paths.len().saturating_sub(5) {
        0 => some,
        more => format!("{some} and {more} more"),
    }
}

/// Everything but whether it fits.
fn check_rules(state: &State, change: &Change) -> Checked {
    let mut p = Vec::new();
    if let Some(new) = change.catalog {
        match &state.catalog {
            Some(old) => p.extend(
                new.check_successor(old)
                    .err()
                    .map(problems)
                    .unwrap_or_default(),
            ),
            None => p.extend(against_releases(new, state)),
        }
        // Names in the current catalog are fixed already, and those in the
        // active manifest are compared with it below.
        let mut fixed = state
            .catalog
            .as_ref()
            .map(|c| c.origins(&mut p))
            .unwrap_or_default();
        if let Some(active) = state.manifests.get(&state.active) {
            fixed.extend(state.fastly_backends(active));
        }
        for (name, origin) in new.origins(&mut p) {
            if !fixed.contains_key(&name) {
                p.extend(state.check_origin(&name, &origin).err());
            }
        }
        // Whether it can be stored at all. The number doesn't matter for that.
        p.extend(new.pack(1, None).err().map(problems).unwrap_or_default());
    }
    let catalog = change.catalog.or(state.catalog.as_ref());
    let documents = |which: &dyn Fn(&Artifact) -> bool| -> Vec<&Document> {
        let artifact = |d: &Document| catalog.and_then(|c| c.artifact_by_path(&d.path));
        let all = change.documents.iter();
        all.filter(|d| artifact(d).is_some_and(which)).collect()
    };
    let new = documents(&|a| state.is_new_document(a));
    // The active manifest may be what the new one corrects.
    let old = documents(&|a| !state.is_new_document(a) && state.is_redescribed(a, change.manifest));
    let active = state.manifests.get(&state.active);
    p.extend(against_documents(
        &new,
        active.into_iter().chain(change.manifest),
    ));
    p.extend(against_documents(&old, change.manifest));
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
        (CatalogMode::Legacy, Some(c)) if c.moved => p.push(format!(
            "{} is legacy, which would still use the old locations of artifacts that were moved",
            catalog::MODE_KEY
        )),
        _ => {}
    }

    let active = state.manifests.get(&state.active);
    if let Some(active) = active
        && (change.catalog.is_some() || change.manifest.is_none())
    {
        p.extend(
            against_catalog(active, state, catalog)
                .into_iter()
                .map(|e| format!("active generation {}: {e}", state.active)),
        );
    }
    if let Some(new) = change.manifest {
        p.extend(against_catalog(new, state, catalog));
        p.extend(against_history(new, state, catalog));
    }

    let mut notes = Vec::new();
    for (generation, manifest) in state.by_preference() {
        if generation == state.active || Some(manifest) == change.manifest {
            continue;
        }
        let mut why = against_catalog(manifest, state, catalog);
        why.extend(against_history(manifest, state, catalog));
        if !why.is_empty() {
            notes.push(format!(
                "generation {generation} can't be activated again: {}",
                why.join("; ")
            ));
        }
    }
    let modules = match new_index(state, change) {
        Some(Ok(index)) => Some(index),
        Some(Err(why)) => {
            notes.push(format!("the new catalog gets no module index: {why}"));
            None
        }
        None => {
            notes.extend(index_note(state, change.manifest));
            None
        }
    };
    Checked {
        problems: p,
        notes,
        entries: state.entries(change, modules.as_ref()),
        modules,
    }
}

/// What is wrong with the module index, if the catalog stays as it is.
fn index_note(state: &State, manifest: Option<&Manifest>) -> Option<String> {
    let catalog = state.catalog.as_ref()?;
    let Some(index) = state.index() else {
        return Some("the catalog has no usable module index; the index command makes one".into());
    };
    let manifest = manifest.or_else(|| state.manifests.get(&state.active))?;
    let source = modules::Source::Manifest(manifest);
    let differs = |a: &&Artifact| source.get(a).is_some_and(|m| index.get(a) != Some(m));
    let a = catalog.artifacts.iter().find(differs)?;
    Some(format!(
        "the module index doesn't have what the manifest says about {}; the index command \
         corrects that",
        a.path
    ))
}

/// Whether the first catalog has every release there is a record of. Later
/// ones can't lose any.
pub(crate) fn against_releases(catalog: &Catalog, state: &State) -> Vec<String> {
    let mut p = Vec::new();
    // The active generation is checked anyway.
    for (generation, manifest) in state.by_preference() {
        if generation == state.active {
            continue;
        }
        if manifest.namespace != catalog.namespace {
            p.push(format!(
                "the namespace is {}, but {} in generation {generation}",
                catalog.namespace, manifest.namespace
            ));
            continue;
        }
        for d in manifest.releases() {
            let Some(a) = catalog.artifact_by_path(&d.path) else {
                p.push(format!(
                    "{} from generation {generation} is not in the first catalog",
                    d.path
                ));
                continue;
            };
            for (field, new, was) in [
                ("sha256", &a.sha256, &d.sha256),
                ("name", &a.name, &d.name),
                ("version", &a.version, &d.version),
            ] {
                if new != was {
                    p.push(format!(
                        "{} has {field} {new} in the first catalog, but {was} in generation {generation}",
                        d.path
                    ));
                }
            }
        }
    }
    p
}

fn against_catalog(manifest: &Manifest, state: &State, catalog: Option<&Catalog>) -> Vec<String> {
    let Some(catalog) = catalog else {
        return Vec::new();
    };
    let mut p = catalog
        .check_manifest(manifest)
        .err()
        .map(problems)
        .unwrap_or_default();
    // That covers only the upstream, but artifacts may still be served from the
    // manifest's own backends, and the Fastly backends are the same.
    let upstream = manifest.backends.get_key_value(&manifest.upstream.backend);
    let upstream = manifest::origins(upstream, &mut p);
    let ours = catalog.origins(&mut p);
    for (name, theirs) in state.fastly_backends(manifest) {
        if let Some(ours) = ours.get(&name)
            && *ours != theirs
            && !upstream.contains_key(&name)
        {
            p.push(format!(
                "backend {name} is {theirs} in the manifest, but {ours} in the catalog"
            ));
        }
    }
    p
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

    for (name, origin) in state.fastly_backends(manifest) {
        p.extend(state.check_origin(&name, &origin).err());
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

pub(crate) fn problems(e: Error) -> Vec<String> {
    match e {
        Error::Manifest(p) | Error::Catalog(p) | Error::Merge(p) => p,
        Error::Index(e) => vec![e],
    }
}

pub(crate) fn done(problems: Vec<String>) -> Result<(), Vec<String>> {
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_prefix_is_checked() {
        let manifest = include_str!("../tests/fixtures/manifest.json");
        let load = |prefix: &str| {
            let mut s = Settings::default();
            for (k, v) in [
                ("active", "1"),
                ("manifest_1", manifest),
                ("path_prefix", prefix),
            ] {
                s.0.insert(k.into(), v.into());
            }
            s.0.insert("catalog_mode".into(), "legacy".into());
            State::load(&s, &[])
        };
        assert!(load("/perl/cpan/").is_ok());
        let err = load("/a/../b").unwrap_err();
        assert!(err[0].contains("path_prefix"), "{err:?}");
    }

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
        let state = State::load(s, &[]).unwrap();
        if let Ok(index) = Modules::collect(catalog, &state.sources(None)) {
            s.0.extend(index.entries(1, 0..0));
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
        // As text: a `Value` would drop the first of the two.
        for twice in [
            json!([item, item]).to_string(),
            r#"{"active": "1", "catalog": "1", "active": "2"}"#.to_string(),
        ] {
            let err = Settings::from_json(&twice).unwrap_err();
            assert!(err.contains("duplicate setting \"active\""), "{err}");
        }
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

    #[track_caller]
    fn fine(checked: &Checked) {
        assert_eq!(
            (&checked.problems[..], &checked.notes[..]),
            (&[][..], &[][..])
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
        fine(&check(&s, &Change::default()));
        fine(&check_manifest(&s, &tools("0.03")));
        fine(&check_manifest(&s, &tools("0.01")));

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
        fine(&check_manifest(&s, &second));
        // Also when the active generation doesn't use it.
        let s = state("2", &[("1", &first), ("2", &second)]);
        contains(&check_manifest(&s, &reused).problems, want);
        fine(&check_manifest(&s, &first));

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
        fine(&check_manifest(&required, &m));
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
        fine(&check(&s, &Change::default()));

        // A new release needs a new catalog, but not the other way round.
        let new = tools("0.03");
        contains(&check_manifest(&s, &new).problems, "0.03.tar.gz is not in");
        let mut second = first.clone();
        second
            .artifacts
            .push(artifact(parsed(&new).releases().nth(1).unwrap()));
        let (catalog, m) = (Some(&second), parsed(&new));
        let manifest = None;
        let checked = check(
            &s,
            &Change {
                catalog,
                manifest,
                manifest_json: None,
                documents: &[],
            },
        );
        assert_eq!(checked.problems, [""; 0]);
        // Only the manifest knows more about it.
        contains(
            &checked.notes,
            "what these provide: L/LO/LOCAL/Personal-Tools-0.03",
        );
        let manifest = Some(&m);
        fine(&check(
            &s,
            &Change {
                catalog,
                manifest,
                manifest_json: None,
                documents: &[],
            },
        ));

        // A catalog without the old releases.
        let mut lost = second.clone();
        lost.artifacts.remove(1);
        let catalog = Some(&lost);
        let problems = check(
            &s,
            &Change {
                catalog,
                manifest,
                manifest_json: None,
                documents: &[],
            },
        )
        .problems;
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
        let checked = check(
            &s,
            &Change {
                catalog,
                manifest,
                manifest_json: None,
                documents: &[],
            },
        );
        assert_eq!(checked.problems, [""; 0]);
        contains(&checked.notes, "generation 1 can't be activated again");
        let rollback = &s.manifests["1"];
        let manifest = Some(rollback);
        contains(
            &check(
                &s,
                &Change {
                    catalog,
                    manifest,
                    manifest_json: None,
                    documents: &[],
                },
            )
            .problems,
            "0.01.tar.gz is withdrawn",
        );
        // The new manifest doesn't select it, but the active one still does.
        let current = withdraw(2);
        let catalog = Some(&current);
        let manifest = Some(&m);
        contains(
            &check(
                &s,
                &Change {
                    catalog,
                    manifest,
                    manifest_json: None,
                    documents: &[],
                },
            )
            .problems,
            "active generation 2: distribution Personal-Tools",
        );

        let mut legacy = s.clone();
        legacy.mode = CatalogMode::Legacy;
        let catalog = Some(&old);
        contains(
            &check(
                &legacy,
                &Change {
                    catalog,
                    manifest,
                    manifest_json: None,
                    documents: &[],
                },
            )
            .problems,
            "still serve withdrawn artifacts",
        );
    }

    fn check_catalog(s: &State, c: &Catalog) -> Checked {
        let catalog = Some(c);
        check(
            s,
            &Change {
                catalog,
                ..Change::default()
            },
        )
    }

    #[test]
    fn the_first_catalog_has_every_release() {
        let s = state("2", &[("1", &tools("0.01")), ("2", &tools("0.02"))]);
        let full = backfill(&s).unwrap().catalog;
        fine(&check_catalog(&s, &full));

        let mut c = full.clone();
        c.artifacts.remove(1);
        c.check_manifest(&s.manifests["2"]).unwrap();
        contains(
            &check_catalog(&s, &c).problems,
            "0.01.tar.gz from generation 1 is not in the first catalog",
        );
        let mut c = full.clone();
        c.artifacts[1].sha256 = "0".repeat(64);
        contains(&check_catalog(&s, &c).problems, "has sha256 0000");
        // The same path, read in another way.
        let mut old = tools("1.2-3");
        let read = |v: &mut Value, name: &str, version: &str| {
            v["name"] = name.into();
            v["version"] = version.into();
        };
        let d = &mut old["distributions"][1];
        d["path"] = "L/LO/LOCAL/Foo-1.2-3.tar.gz".into();
        read(d, "Foo", "1.2-3");
        let s = state("2", &[("1", &old), ("2", &tools("0.02"))]);
        let mut v = serde_json::to_value(backfill(&s).unwrap().catalog).unwrap();
        read(&mut v["artifacts"][0], "Foo-1.2", "3");
        let c = Catalog::from_json(&v.to_string()).unwrap();
        let problems = check_catalog(&s, &c).problems;
        contains(
            &problems,
            "has name Foo-1.2 in the first catalog, but Foo in",
        );
        contains(
            &problems,
            "has version 3 in the first catalog, but 1.2-3 in",
        );

        // Without the generation that has it, there is nothing to miss.
        let mut c = full.clone();
        c.artifacts.remove(1);
        let all = settings("2", &[("1", &tools("0.01")), ("2", &tools("0.02"))]);
        let s = State::load(&all, &["1".into()]).unwrap();
        fine(&check_catalog(&s, &c));
    }

    #[test]
    fn a_catalog_keeps_the_origins_of_backends() {
        // Only the older generation uses `old`, directly or for redirects.
        let mut direct = manifest();
        direct["backends"]["old"] = json!({"type": "http", "base_url": "https://old.example"});
        let mut redirect = manifest();
        redirect["backends"]["cpan"]["redirects"] =
            json!({"allow": [{"host": "old.example", "backend": "old"}]});
        for older in [direct, redirect] {
            let s = state("2", &[("1", &older), ("2", &manifest())]);
            let first = backfill(&s).unwrap().catalog;
            let with = |field: &str, name: &str, v: Value| {
                let mut c = serde_json::to_value(&first).unwrap();
                c[field][name] = v;
                check_catalog(&s, &Catalog::from_json(&c.to_string()).unwrap())
            };
            let backend = |url: &str| json!({"type": "http", "base_url": url});
            let want = "backend old can't change from https://old.example to https://new.example";
            fine(&with("backends", "old", backend("https://old.example/x")));
            let changed = with("backends", "old", backend("https://new.example"));
            contains(&changed.problems, want);
            let mut other = backend("https://x.example");
            other["redirects"] = json!({"allow": [{"host": "new.example", "backend": "old"}]});
            contains(&with("backends", "x", other).problems, want);
            fine(&with(
                "retired_backends",
                "old",
                "https://old.example".into(),
            ));
            let retired = with("retired_backends", "old", "https://new.example".into());
            contains(&retired.problems, want);
        }
    }

    #[test]
    fn a_catalog_matches_the_backends_that_legacy_mode_uses() {
        let mut s = settings("1", &[("1", &manifest())]);
        let mut c = backfill(&State::load(&s, &[]).unwrap()).unwrap().catalog;
        c.backends.insert(
            "github".into(),
            serde_json::from_value(json!({"type": "http", "base_url": "https://new.example"}))
                .unwrap(),
        );
        c.check_manifest(&parsed(&manifest())).unwrap();
        let want = "active generation 1: backend github is https://github.com in the manifest, \
                    but https://new.example in the catalog";
        contains(
            &check_catalog(&State::load(&s, &[]).unwrap(), &c).problems,
            want,
        );
        // The mode may not have been set yet.
        s.0.remove("catalog_mode");
        contains(
            &check_catalog(&State::load(&s, &[]).unwrap(), &c).problems,
            want,
        );

        // Also once it is published, and for the next manifest.
        s.0.insert("catalog_mode".into(), "legacy".into());
        publish(&mut s, &c);
        let s = State::load(&s, &[]).unwrap();
        contains(&check(&s, &Change::default()).problems, want);
        contains(
            &check_manifest(&s, &manifest()).problems,
            "but https://new.example in",
        );
    }

    #[test]
    fn everything_must_fit_during_publication() {
        // Three entries, or six with a catalog in one part, and two for its module
        // index. Plus others.
        let full = |others: usize| {
            let mut s = settings("1", &[("1", &manifest())]);
            for i in 0..others {
                s.0.insert(format!("other_{i}"), String::new());
            }
            s
        };
        let load = |s: &Settings| State::load(s, &[]).unwrap();
        let s = load(&full(492));
        let c = backfill(&s).unwrap().catalog;
        let checked = check_catalog(&s, &c);
        fine(&checked);
        assert_eq!(checked.entries, 500);
        // The catalog is more important.
        for others in [493, 494] {
            let checked = check_catalog(&load(&full(others)), &c);
            assert_eq!(checked.problems, [""; 0]);
            contains(&checked.notes, "no module index: it doesn't fit");
            assert_eq!((checked.entries, checked.modules), (others + 6, None));
        }

        let s = load(&full(495));
        let want = "needs 501 Config Store entries, 3 more than now";
        contains(&check_catalog(&s, &c).problems, want);
        // A backfill still gives a result, since deleting comes later.
        contains(&backfill(&s).unwrap().notes, want);
        // Without a change there is nothing to add.
        fine(&check(&s, &Change::default()));

        // With another catalog, both are there for a while.
        let mut big = c.clone();
        for i in 0..200 {
            let mut a = c.artifacts[1].clone();
            a.version = format!("1.{i}");
            a.path = format!("L/LO/LOCAL/Personal-Tools-1.{i}.tar.gz");
            big.artifacts.push(a);
        }
        let parts = big.pack(1, None).unwrap().parts.len();
        assert!(parts > 5);
        let mut old = full(0);
        publish(&mut old, &big);
        let before = old.0.len();
        assert_eq!(check_catalog(&load(&old), &big).entries, before + parts + 1);
        // What an interrupted publication left is replaced.
        old.0.insert("catalog_2_0".into(), String::new());
        assert_eq!(check_catalog(&load(&old), &big).entries, before + parts + 1);
        for i in 0..(500 - before - parts) {
            old.0.insert(format!("other_{i}"), String::new());
        }
        contains(&check_catalog(&load(&old), &big).problems, "needs 501");

        // A new manifest, in one entry or in several, unlike an old one.
        let m = parsed(&manifest());
        let entries = |json: Option<&str>, others: usize| {
            let change = Change {
                catalog: None,
                manifest: Some(&m),
                manifest_json: json,
                documents: &[],
            };
            check(&load(&full(others)), &change)
        };
        assert_eq!(entries(None, 0).entries, 3);
        assert_eq!(entries(Some(&"x".repeat(8000)), 0).entries, 4);
        assert_eq!(entries(Some(&"x".repeat(8001)), 0).entries, 6);
        fine(&entries(Some("x"), 496));
        contains(&entries(Some("x"), 497).problems, "needs 501");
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
