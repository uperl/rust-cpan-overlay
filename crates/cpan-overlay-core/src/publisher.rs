//! Publishing a catalog and a manifest, in the order of section 9 of
//! `docs/HISTORICAL-ARTIFACTS.md`.
//!
//! What clients get only changes with the two pointers, and each is switched
//! only when everything that it refers to is there. So it can stop anywhere, and
//! be continued with [`Publication::resume`].
//!
//! A catalog is claimed by creating its header: Fastly refuses to create a key
//! that exists, also if two try at once. Manifests have no such protection, so
//! an overlay still needs a single publisher.

pub mod edit;
pub mod migrate;
pub mod modules;

use crate::catalog::{self, Artifact, Catalog, Header};
use crate::manifest::{self, ACTIVE_KEY, Backends, Manifest};
use crate::modules::numbered as index_number;
use crate::publish::{self, Change, Settings, State, done, problems};
use crate::published::CatalogMode;
use crate::release::Document;

/// How often a write is tried.
const TRIES: usize = 3;

/// The overlay to change, and what else publishing needs.
pub trait Environment {
    /// All settings, up to date.
    fn list(&self) -> Result<Settings, String>;
    /// Add a setting. `false` if the key exists, which must leave it unchanged.
    /// After an error, it may have been added or not.
    fn create(&self, key: &str, value: &str) -> Result<bool, String>;
    /// Change a setting that exists.
    fn update(&self, key: &str, value: &str) -> Result<(), String>;
    fn delete(&self, key: &str) -> Result<(), String>;

    /// Check that the bytes of all these artifacts are in place, if they aren't
    /// withdrawn.
    fn verify(&self, artifacts: &Catalog) -> Result<(), Vec<String>>;
    /// The metadata documents of all these artifacts that have one and aren't
    /// withdrawn, with the right digest.
    fn documents(&self, artifacts: &Catalog) -> Result<Vec<Document>, Vec<String>>;
    /// Keep a copy of the settings before the first change.
    fn back_up(&self, settings: &Settings) -> Result<(), String>;
    /// Wait until the current catalog is seen everywhere, and check that these
    /// artifacts are served if `served`, or refused if withdrawn. This is
    /// repeated if it fails or is interrupted, and then publication is resumed.
    fn propagate(&self, artifacts: &Catalog, served: bool) -> Result<(), Vec<String>>;
    /// Wait until it is seen everywhere that the catalog is no longer used, and
    /// check that these artifacts are served, and that the `gone` paths, which
    /// only the catalog has, are not.
    fn propagate_undo(&self, artifacts: &Catalog, gone: &[&str]) -> Result<(), Vec<String>>;
    /// Check that the build that is deployed knows the catalog. `path` was never
    /// published: it is a 404 either way, but only such a build says `no-store`.
    fn knows_catalog(&self, path: &str) -> Result<(), Vec<String>>;
    /// Wait a moment before trying again.
    fn pause(&self);
    fn say(&self, message: &str);
}

/// What to publish.
#[derive(Debug, Clone, Copy, Default)]
pub struct Publication<'a> {
    /// Without one, a manifest's new releases are [added](publish::extend) to the
    /// current catalog, if there is one.
    pub catalog: Option<&'a Catalog>,
    pub manifest: Option<Select<'a>>,
    /// Generations that can't be read.
    pub ignore: &'a [String],
    /// Continue an earlier publication of the same, if no other publisher is
    /// running.
    pub resume: bool,
    /// Without it, only check whether this can be published.
    pub confirmed: bool,
}

/// The manifest to activate.
#[derive(Debug, Clone, Copy)]
pub enum Select<'a> {
    /// A new one, as [compact](publish::compact_manifest) JSON.
    New { generation: &'a str, json: &'a str },
    /// One that is there, by generation.
    Existing(&'a str),
}

/// Settings that belong together, to be created in this order.
type Entries = Vec<(String, String)>;

/// Publish a catalog, a manifest or both.
pub fn publish(env: &impl Environment, new: &Publication) -> Result<(), Vec<String>> {
    let settings = env.list().map_err(one)?;
    // What an interrupted run of this left is not counted as there.
    let mut readable = settings.clone();
    let mut entries = Entries::new();
    if let Some(Select::New { generation, json }) = new.manifest {
        if !manifest::valid_generation(generation) {
            return Err(one(format!("invalid generation name {generation:?}")));
        }
        entries = publish::manifest_entries(generation, json);
        check_name(&settings, generation, &entries)?;
        let active = settings.0.get(ACTIVE_KEY).map(String::as_str) == Some(generation);
        let exists = settings.generations().contains(generation);
        unfinished(&settings, &entries, exists, new.resume || active)
            .map_err(|e| one(format!("generation {generation}: {e}")))?;
        if !active {
            for (key, _) in &entries {
                readable.0.remove(key);
            }
        }
    }
    if new.resume && new.catalog.is_some() && !settings.0.contains_key(catalog::POINTER_KEY) {
        // Otherwise this looks like a pointer that was lost. If it was, the
        // same catalog is right too.
        readable.0.retain(|k, _| numbered(k) != Some(1));
    }
    let state = State::load(&readable, new.ignore)?;

    let (generation, manifest, json) = match new.manifest {
        None => (None, None, None),
        Some(Select::Existing(g)) => {
            let m = state.manifests.get(g);
            let m = m.ok_or_else(|| one(format!("there is no generation {g}")))?;
            (Some(g), Some(m.clone()), None)
        }
        Some(Select::New { generation, json }) => {
            let m = Manifest::from_json(json).map_err(problems)?;
            (Some(generation), Some(m), Some(json))
        }
    };
    let extended = match (new.catalog, &state.catalog, &manifest) {
        (None, Some(current), Some(manifest)) => publish::extend(current, manifest)?,
        _ => None,
    };
    if let Some(extended) = &extended {
        for path in &extended.added {
            env.say(&format!("new in the catalog: {path}"));
        }
        for note in &extended.notes {
            env.say(&format!("note: {note}"));
        }
    }
    let wanted = new.catalog.or(extended.as_ref().map(|e| &e.catalog));

    // The parts that are done already, as after an interruption.
    let catalog = wanted.filter(|c| state.catalog.as_ref() != Some(*c));
    let generation = generation.filter(|g| *g != state.active);
    let change = Change {
        catalog,
        manifest: manifest.as_ref(),
        manifest_json: json,
        documents: &[],
    };
    let needed = publish::documents_needed(&state, &change);
    let mut documents = read_documents(env, catalog, needed.new)?;
    match read_documents(env, catalog, needed.only_record) {
        Ok(more) => documents.extend(more),
        // A withdrawal must not depend on that.
        Err(problems) => {
            for p in problems {
                env.say(&format!("warning: module index: {p}"));
            }
        }
    }
    let checked = publish::check(
        &state,
        &Change {
            documents: &documents,
            ..change
        },
    );
    for note in &checked.notes {
        env.say(&format!("note: {note}"));
    }
    done(checked.problems)?;
    // Nothing is left to write. That doesn't show whether the catalog has
    // propagated: not if it was published alone, nor if the manifest was active
    // before it, as when that is repaired. So look again if asked to resume.
    let wanted = if catalog.is_none() && generation.is_none() && manifest.is_some() {
        if !new.resume || state.catalog.is_none() {
            env.say("this is published already; resume it to check the overlay again");
            return Ok(());
        }
        state.catalog.as_ref()
    } else {
        wanted
    };
    if wanted.is_none() && generation.is_none() {
        env.say("there is nothing to publish");
        return Ok(());
    }
    let prepared = catalog
        .map(|c| prepare(&settings, &state, c, new.resume))
        .transpose()?;

    let targets = Targets::new(
        &settings,
        &state,
        wanted,
        manifest.as_ref().filter(|_| generation.is_some()),
    );
    let all = [&available(&targets.catalog), &targets.manifest];
    env.say(&format!(
        "verifying {} artifacts",
        all.iter().map(|c| c.artifacts.len()).sum::<usize>()
    ));
    for artifacts in all {
        if !artifacts.artifacts.is_empty() {
            env.verify(artifacts)?;
        }
    }
    if !new.confirmed {
        if let Some((number, _)) = &prepared {
            let index = match &checked.modules {
                Some(_) => " with a module index",
                None => "",
            };
            env.say(&format!("would publish catalog {number}{index}"));
        }
        if targets.propagate {
            env.say("would wait for the catalog to propagate");
        }
        if let Some(g) = generation {
            env.say(&format!("would activate generation {g}"));
        }
        return Ok(());
    }

    if catalog.is_some() || generation.is_some() {
        env.back_up(&settings).map_err(one)?;
    }
    let mut pointers = Pointers::of(&settings);
    if let (Some((number, entries)), Some(catalog)) = (&prepared, catalog) {
        env.say(&format!("writing catalog {number}"));
        create_all(env, &settings, entries, new.resume)?;
        let now = env.list().map_err(one)?;
        pointers.check(&now)?;
        if stored(&now, *number)? != *catalog {
            return Err(one(format!("catalog {number} is not what was written")));
        }
        // What archives need must not wait for this, such as a withdrawal, so a
        // failure is no reason to stop.
        if let Err(problems) = modules::write(env, *number, checked.modules.as_ref()) {
            for p in problems {
                env.say(&format!("warning: module index: {p}"));
            }
            env.say("the catalog has no module index; use the index command afterwards");
        }
        pointers.check(&env.list().map_err(one)?)?;
        let value = number.to_string();
        if state.number == 0 {
            // This also fails if someone else was first.
            create(env, catalog::POINTER_KEY, &value, false)?;
        } else {
            update(env, catalog::POINTER_KEY, &value)?;
        }
        pointers.catalog = Some(value);
        let now = env.list().map_err(one)?;
        pointers.check(&now)?;
        env.say(&format!("catalog {number} is current"));
    }

    if targets.propagate {
        env.propagate(&targets.catalog, state.mode == CatalogMode::Required)?;
    }
    let Some(generation) = generation else {
        return Ok(());
    };
    if json.is_some() {
        env.say(&format!("writing generation {generation}"));
        create_all(env, &settings, &entries, new.resume)?;
    }
    let now = env.list().map_err(one)?;
    pointers.check(&now)?;
    let (written, _) = Manifest::load(generation, |key| now.get(key)).map_err(one)?;
    if Some(&written) != manifest.as_ref() {
        return Err(one(format!(
            "generation {generation} is not what was checked"
        )));
    }
    update(env, ACTIVE_KEY, generation)?;
    pointers.active = Some(generation.to_string());
    pointers.check(&env.list().map_err(one)?)?;
    env.say(&format!("generation {generation} is active"));
    Ok(())
}

/// Delete a catalog that was never finished, so that another can be published.
/// Only do this if no other publisher is running.
pub fn discard(env: &impl Environment, confirmed: bool) -> Result<(), Vec<String>> {
    let settings = env.list().map_err(one)?;
    let current = match settings.0.get(catalog::POINTER_KEY) {
        Some(n) => catalog::parse_number(n).map_err(problems)?,
        None => 0,
    };
    let mut keys: Vec<&String> = settings
        .0
        .keys()
        .filter(|k| any_number(k).is_some_and(|n| n > current))
        .collect();
    if keys.is_empty() {
        env.say("there is no unfinished catalog");
        return Ok(());
    }
    if current == 0 {
        // Nothing may be deleted if the pointer was lost instead.
        let legacy = settings.0.get(catalog::MODE_KEY).map(|m| m.trim()) == Some("legacy");
        if !legacy || keys.iter().any(|k| any_number(k) != Some(1)) {
            return Err(one(format!(
                "there is no {}, which may have been lost, so {} may be in use; see section 5.1 \
                 of the design",
                catalog::POINTER_KEY,
                keys[0]
            )));
        }
    }
    // The header claims the number, so it goes last.
    keys.sort_by_key(|k| {
        let catalog = numbered(k).is_some();
        (catalog, catalog && k.matches('_').count() == 1, *k)
    });
    if !confirmed {
        for key in keys {
            env.say(&format!("would delete {key}"));
        }
        return Ok(());
    }
    env.back_up(&settings).map_err(one)?;
    Pointers::of(&settings).check(&env.list().map_err(one)?)?;
    for key in keys {
        env.say(&format!("deleting {key}"));
        env.delete(key).map_err(|e| one(format!("{key}: {e}")))?;
    }
    Ok(())
}

/// The number in `catalog_<N>` or `catalog_<N>_<i>`.
fn numbered(key: &str) -> Option<u32> {
    catalog::number_in(key, "catalog_")
}

/// The same, or that of a module index.
fn any_number(key: &str) -> Option<u32> {
    numbered(key).or_else(|| index_number(key))
}

/// The metadata documents of these artifacts of a catalog.
fn read_documents(
    env: &impl Environment,
    catalog: Option<&Catalog>,
    artifacts: Vec<Artifact>,
) -> Result<Vec<Document>, Vec<String>> {
    match catalog {
        Some(catalog) if !artifacts.is_empty() => env.documents(&Catalog {
            artifacts,
            ..catalog.clone()
        }),
        _ => Ok(Vec::new()),
    }
}

/// The number and settings of the next catalog.
fn prepare(
    settings: &Settings,
    state: &State,
    catalog: &Catalog,
    resume: bool,
) -> Result<(u32, Entries), Vec<String>> {
    let previous = match settings.0.get(&catalog::header_key(state.number)) {
        Some(json) if state.number > 0 => {
            Some(Header::from_json(state.number, json).map_err(problems)?)
        }
        _ => None,
    };
    let number = state
        .number
        .checked_add(1)
        .ok_or_else(|| one("there are too many catalogs"))?;
    let packed = catalog.pack(number, previous.as_ref()).map_err(problems)?;
    let header = serde_json::to_string(&packed.header).map_err(|e| one(e.to_string()))?;
    let mut entries = vec![(catalog::header_key(number), header)];
    for (i, part) in packed.parts.into_iter().enumerate() {
        entries.push((catalog::part_key(number, i), part));
    }
    let exists = settings.0.keys().any(|k| numbered(k) == Some(number));
    unfinished(settings, &entries, exists, resume)
        .map_err(|e| one(format!("catalog {number}: {e}")))?;
    Ok((number, entries))
}

/// Check that the keys of a new generation mean only that. `a.parts` would be stored
/// where the number of parts of `a` is, and `a.3` where part 3 of it is. Nothing
/// may change for the other generations, also not for one that is incomplete.
fn check_name(settings: &Settings, generation: &str, entries: &Entries) -> Result<(), Vec<String>> {
    let mut want = settings.generations();
    want.insert(generation.to_string());
    let mut after = settings.clone();
    after.0.extend(entries.iter().cloned());
    if generation.ends_with(".parts") || after.generations() != want {
        return Err(one(format!(
            "generation {generation}: its keys could be mistaken for parts of another \
             generation; use another name"
        )));
    }
    Ok(())
}

/// Check that nothing is stored under a name yet, or if this may `resume`, only
/// some of the same `entries`. `exists` says whether there is anything at all.
fn unfinished(
    settings: &Settings,
    entries: &Entries,
    exists: bool,
    resume: bool,
) -> Result<(), String> {
    let mut same = false;
    for (key, value) in entries {
        match settings.0.get(key) {
            Some(old) if old == value => same = true,
            Some(_) => return Err(format!("{key} exists already, with something else")),
            None => {}
        }
    }
    if exists && !same {
        return Err("it exists already, with something else".into());
    }
    if same && !resume {
        return Err(
            "it exists already: another publisher is running, or was interrupted. If none is \
             running, resume it"
                .into(),
        );
    }
    Ok(())
}

/// What must be in place, because the overlay is about to rely on it.
struct Targets {
    /// Artifacts in the new or current catalog, at the locations there: new and
    /// moved ones, and if the catalog is what is served, those that are newly
    /// selected or withdrawn.
    catalog: Catalog,
    /// In legacy mode, artifacts that the new manifest has at other locations
    /// than the active one, or that this doesn't have. Without those that are the
    /// same in `catalog`.
    manifest: Catalog,
    /// Whether something in `catalog` may not have reached every location yet.
    propagate: bool,
}

impl Targets {
    /// `catalog` is the one to publish, even if it is current already, and
    /// `manifest` the one to activate.
    fn new(
        settings: &Settings,
        state: &State,
        catalog: Option<&Catalog>,
        manifest: Option<&Manifest>,
    ) -> Self {
        let active = &state.manifests[&state.active];
        let required = state.mode == CatalogMode::Required;

        // What locations may still have instead.
        let mut previous = state.catalog.clone();
        let mut certain = false;
        if catalog.is_none() || catalog == state.catalog.as_ref() {
            let number = state.number.saturating_sub(1);
            previous = stored(settings, number).ok();
            // It may only be deleted after its successor has propagated.
            certain = number > 0 && !settings.0.contains_key(&catalog::header_key(number));
        }
        let mut ours = catalog
            .or(state.catalog.as_ref())
            .cloned()
            .unwrap_or_else(|| located(active, |_| false));
        let backends = ours.backends.clone();
        let is_new = |a: &Artifact| !has(previous.as_ref(), a, &backends);
        ours.artifacts.retain(|a| {
            let selects = |m: &Manifest| m.distribution_by_path(&a.path).is_some();
            let selected = required && manifest.is_some_and(selects) && !selects(active);
            selected || (catalog.is_some() && is_new(a))
        });
        let propagate = catalog.is_some() || (!certain && ours.artifacts.iter().any(is_new));

        let old = located(active, |_| true);
        let theirs = match manifest {
            Some(m) if !required => located(m, |a| {
                !has(Some(&old), a, &m.backends) && !has(Some(&ours), a, &m.backends)
            }),
            _ => located(active, |_| false),
        };
        Targets {
            catalog: ours,
            manifest: theirs,
            propagate,
        }
    }
}

/// The part of a catalog that isn't withdrawn.
fn available(catalog: &Catalog) -> Catalog {
    let mut available = catalog.clone();
    available.artifacts.retain(|a| a.withdrawn.is_none());
    available
}

/// Whether a catalog has the same record, for the same place.
fn has(catalog: Option<&Catalog>, a: &Artifact, backends: &Backends) -> bool {
    catalog.is_some_and(|c| {
        c.artifact_by_path(&a.path) == Some(a)
            && a.backend
                .as_ref()
                .is_none_or(|b| c.backends.get(b) == backends.get(b))
    })
}

/// Some releases of a manifest, where that says they are.
fn located(m: &Manifest, which: impl Fn(&Artifact) -> bool) -> Catalog {
    Catalog {
        catalog_version: catalog::CATALOG_VERSION,
        namespace: m.namespace.clone(),
        backends: m.backends.clone(),
        retired_backends: Default::default(),
        moved: false,
        artifacts: m.releases().map(publish::artifact).filter(which).collect(),
    }
}

/// What a publisher relies on not to change meanwhile.
struct Pointers {
    active: Option<String>,
    catalog: Option<String>,
    mode: Option<String>,
}

impl Pointers {
    fn of(settings: &Settings) -> Self {
        let get = |key: &str| settings.0.get(key).cloned();
        Pointers {
            active: get(ACTIVE_KEY),
            catalog: get(catalog::POINTER_KEY),
            mode: get(catalog::MODE_KEY),
        }
    }

    fn check(&self, now: &Settings) -> Result<(), Vec<String>> {
        let now = Pointers::of(now);
        let mut p = Vec::new();
        for (key, want, is) in [
            (ACTIVE_KEY, &self.active, &now.active),
            (catalog::POINTER_KEY, &self.catalog, &now.catalog),
            (catalog::MODE_KEY, &self.mode, &now.mode),
        ] {
            if want != is {
                let show = |v: &Option<String>| v.clone().unwrap_or("missing".into());
                p.push(format!(
                    "{key} should be {}, but is {}: is another publisher running?",
                    show(want),
                    show(is)
                ));
            }
        }
        done(p)
    }
}

/// The catalog with this number, whether it is current or not.
fn stored(settings: &Settings, number: u32) -> Result<Catalog, Vec<String>> {
    let need = |key: String| {
        let value = settings.0.get(&key).cloned();
        value.ok_or_else(|| one(format!("{key} is missing")))
    };
    let header =
        Header::from_json(number, &need(catalog::header_key(number))?).map_err(problems)?;
    let parts = (0..header.parts)
        .map(|i| need(catalog::part_key(number, i)))
        .collect::<Result<Vec<_>, _>>()?;
    Catalog::unpack(&header, &parts).map_err(problems)
}

/// Create all entries but those that were there at the start, which are known
/// to be the same. One at a time: Fastly refuses concurrent changes.
fn create_all(
    env: &impl Environment,
    settings: &Settings,
    entries: &Entries,
    resume: bool,
) -> Result<(), Vec<String>> {
    for (key, value) in entries {
        if !settings.0.contains_key(key) {
            create(env, key, value, resume)?;
        }
    }
    Ok(())
}

/// Create one entry. That the key exists is only fine if an earlier try may have
/// created it, or a publication that is resumed.
fn create(
    env: &impl Environment,
    key: &str,
    value: &str,
    mut maybe_ours: bool,
) -> Result<(), Vec<String>> {
    let mut tries = 1;
    loop {
        match env.create(key, value) {
            Ok(true) => return Ok(()),
            Ok(false) => {
                let same = env.list().map_err(one)?.0.get(key).map(String::as_str) == Some(value);
                return if maybe_ours && same {
                    Ok(())
                } else {
                    Err(one(format!(
                        "{key} exists already: is another publisher running?"
                    )))
                };
            }
            Err(e) if tries == TRIES => return Err(one(format!("{key}: {e}"))),
            Err(_) => maybe_ours = true,
        }
        tries += 1;
        env.pause();
    }
}

fn update(env: &impl Environment, key: &str, value: &str) -> Result<(), Vec<String>> {
    let mut tries = 1;
    loop {
        match env.update(key, value) {
            Ok(()) => return Ok(()),
            Err(e) if tries == TRIES => return Err(one(format!("{key}: {e}"))),
            Err(_) => {}
        }
        tries += 1;
        env.pause();
    }
}

/// Delete a key. If that fails, it may be gone nevertheless.
fn delete(env: &impl Environment, key: &str) -> Result<(), Vec<String>> {
    let mut tries = 1;
    loop {
        match env.delete(key) {
            Ok(()) => return Ok(()),
            Err(_) if !env.list().map_err(one)?.0.contains_key(key) => return Ok(()),
            Err(e) if tries == TRIES => return Err(one(format!("{key}: {e}"))),
            Err(_) => {}
        }
        tries += 1;
        env.pause();
    }
}

fn one(problem: impl Into<String>) -> Vec<String> {
    vec![problem.into()]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::load_catalog;
    use serde_json::{Value, json};
    use std::cell::{Cell, RefCell};

    /// A Config Store that behaves like Fastly's, and can fail.
    #[derive(Default)]
    pub(super) struct Fake {
        pub(super) settings: RefCell<Settings>,
        /// Fail for good after this many writes.
        pub(super) dies_after: Cell<Option<usize>>,
        /// Report an error for the next writes, although they are done.
        lies: Cell<usize>,
        /// Do this to the settings after so many writes, as someone else.
        meddle: Cell<Option<(usize, &'static str, &'static str)>>,
        pub(super) writes: Cell<usize>,
        pub(super) missing: RefCell<Vec<String>>,
        /// The new catalog isn't seen yet.
        pub(super) slow: Cell<bool>,
        pub(super) old_build: Cell<bool>,
        pub(super) documents: RefCell<Vec<Document>>,
        /// Fail to write keys that start with this.
        pub(super) refuses: Cell<Option<&'static str>>,
        pub(super) log: RefCell<Vec<String>>,
    }

    impl Fake {
        pub(super) fn new(settings: Settings) -> Self {
            Fake {
                settings: settings.into(),
                ..Fake::default()
            }
        }

        fn write(&self, change: impl FnOnce(&mut Settings)) -> Result<(), String> {
            if self.dies_after.get() == Some(self.writes.get()) {
                return Err("connection lost".into());
            }
            change(&mut self.settings.borrow_mut());
            self.writes.set(self.writes.get() + 1);
            if let Some((after, key, value)) = self.meddle.get()
                && after == self.writes.get()
            {
                self.settings
                    .borrow_mut()
                    .0
                    .insert(key.into(), value.into());
            }
            if self.lies.get() > 0 {
                self.lies.set(self.lies.get() - 1);
                return Err("timed out".into());
            }
            Ok(())
        }

        fn note(&self, what: String) {
            self.log.borrow_mut().push(what);
        }

        pub(super) fn logged(&self, what: &str) -> bool {
            self.log.borrow().iter().any(|l| l.contains(what))
        }

        pub(super) fn get(&self, key: &str) -> Option<String> {
            self.settings.borrow().0.get(key).cloned()
        }

        /// What the server would do with these settings.
        pub(super) fn server(&self) -> (String, Manifest, Option<Catalog>) {
            let settings = self.settings.borrow();
            let get = |key: &str| settings.get(key);
            let active = self.get(ACTIVE_KEY).unwrap();
            let (manifest, _) = Manifest::load(&active, get).unwrap();
            let catalog = load_catalog(get).unwrap();
            if let Some(c) = &catalog {
                c.check_manifest(&manifest).unwrap();
            }
            (active, manifest, catalog)
        }
    }

    impl Environment for Fake {
        fn list(&self) -> Result<Settings, String> {
            Ok(self.settings.borrow().clone())
        }
        fn create(&self, key: &str, value: &str) -> Result<bool, String> {
            assert!(value.is_ascii() && value.len() <= catalog::MAX_PART_LEN);
            if self.refuses.get().is_some_and(|r| key.starts_with(r)) {
                return Err("refused".into());
            }
            if self.get(key).is_some() {
                return Ok(false);
            }
            self.write(|s| {
                s.0.insert(key.into(), value.into());
            })?;
            Ok(true)
        }
        fn update(&self, key: &str, value: &str) -> Result<(), String> {
            self.get(key).ok_or("not found")?;
            self.write(|s| {
                s.0.insert(key.into(), value.into());
            })
        }
        fn delete(&self, key: &str) -> Result<(), String> {
            self.get(key).ok_or("not found")?;
            self.write(|s| {
                s.0.remove(key);
            })
        }
        fn verify(&self, new: &Catalog) -> Result<(), Vec<String>> {
            let paths: Vec<_> = new.artifacts.iter().map(|a| a.path.clone()).collect();
            self.note(format!("verify {}", paths.join(" ")));
            for a in &new.artifacts {
                self.note(format!("objects {}", a.object.as_deref().unwrap()));
            }
            done(
                self.missing
                    .borrow()
                    .iter()
                    .filter(|m| paths.contains(m))
                    .cloned()
                    .collect(),
            )
        }
        fn documents(&self, of: &Catalog) -> Result<Vec<Document>, Vec<String>> {
            let all = self.documents.borrow();
            let wanted = of.artifacts.iter().filter(|a| a.metadata.is_some());
            wanted
                .map(|a| {
                    self.note(format!("document {}", a.path));
                    let found = all.iter().find(|d| d.path == a.path).cloned();
                    found.ok_or_else(|| one(format!("{}: no document", a.path)))
                })
                .collect()
        }
        fn back_up(&self, settings: &Settings) -> Result<(), String> {
            assert_eq!(self.writes.get(), 0, "changed before the backup");
            assert_eq!(*settings, *self.settings.borrow());
            self.note("back up".into());
            Ok(())
        }
        fn propagate(&self, new: &Catalog, served: bool) -> Result<(), Vec<String>> {
            self.note(format!("propagate {} {served}", new.artifacts.len()));
            if self.slow.get() {
                return Err(one("not seen yet"));
            }
            Ok(())
        }
        fn propagate_undo(&self, artifacts: &Catalog, gone: &[&str]) -> Result<(), Vec<String>> {
            let served = artifacts.artifacts.len();
            self.note(format!("propagate undo {served} {gone:?}"));
            if self.slow.get() {
                return Err(one("not seen yet"));
            }
            Ok(())
        }
        fn knows_catalog(&self, _: &str) -> Result<(), Vec<String>> {
            if self.old_build.get() {
                return Err(one("an old build"));
            }
            Ok(())
        }
        fn pause(&self) {}
        fn say(&self, message: &str) {
            self.note(message.into());
        }
    }

    /// The sample manifest with Personal-Tools at another version, and a
    /// description that needs escaping.
    pub(super) fn tools(version: &str) -> String {
        let text = include_str!("../tests/fixtures/manifest.json");
        let mut v: Value = serde_json::from_str(text).unwrap();
        v["site"]["description"] = "é 🐪".into();
        let file = format!("Personal-Tools-{version}.tar.gz");
        let d = &mut v["distributions"][1];
        d["version"] = version.into();
        d["path"] = path(version).into();
        d["object"] = file.into();
        d["sha256"] = crate::sha256_hex(version.as_bytes()).into();
        publish::compact_manifest(&v.to_string()).unwrap()
    }

    pub(super) fn path(version: &str) -> String {
        format!("L/LO/LOCAL/Personal-Tools-{version}.tar.gz")
    }

    /// A manifest that needs several entries.
    pub(super) fn long(version: &str) -> String {
        let mut v: Value = serde_json::from_str(&tools(version)).unwrap();
        v["site"]["description"] = "é".repeat(3000).into();
        publish::compact_manifest(&v.to_string()).unwrap()
    }

    /// An overlay with generation 1 in legacy mode, without a catalog.
    pub(super) fn legacy() -> Settings {
        Settings::from_json(
            &json!({"active": "1", "catalog_mode": "legacy", "manifest_1": tools("0.01")})
                .to_string(),
        )
        .unwrap()
    }

    pub(super) fn state(s: &Settings) -> State {
        State::load(s, &[]).unwrap()
    }

    /// An overlay with generation 1 and catalog 1.
    pub(super) fn required() -> (Settings, Catalog) {
        let first = publish::backfill(&state(&legacy())).unwrap().catalog;
        let env = Fake::new(legacy());
        run(&env, Some(&first), None).unwrap();
        let mut s = env.settings.into_inner();
        s.0.insert("catalog_mode".into(), "required".into());
        (s, first)
    }

    /// `catalog` with the releases of a manifest, and padding for more parts.
    pub(super) fn extended(catalog: &Catalog, json: &str, padding: usize) -> Catalog {
        let mut new = catalog.clone();
        for d in Manifest::from_json(json).unwrap().releases() {
            if new.artifact_by_path(&d.path).is_none() {
                new.artifacts.push(publish::artifact(d));
            }
        }
        for i in 0..padding {
            let mut a = new.artifacts[1].clone();
            a.version = format!("9.{i}");
            a.path = path(&a.version);
            new.artifacts.push(a);
        }
        new
    }

    pub(super) fn publication<'a>(
        catalog: Option<&'a Catalog>,
        json: Option<&'a str>,
    ) -> Publication<'a> {
        Publication {
            catalog,
            manifest: json.map(|json| Select::New {
                generation: "2.0",
                json,
            }),
            confirmed: true,
            ..Publication::default()
        }
    }

    fn run(env: &Fake, catalog: Option<&Catalog>, json: Option<&str>) -> Result<(), Vec<String>> {
        publish(env, &publication(catalog, json))
    }

    fn resume(
        env: &Fake,
        catalog: Option<&Catalog>,
        json: Option<&str>,
    ) -> Result<(), Vec<String>> {
        let resume = true;
        publish(
            env,
            &Publication {
                resume,
                ..publication(catalog, json)
            },
        )
    }

    #[track_caller]
    pub(super) fn fails(result: Result<(), Vec<String>>, want: &str) {
        let err = result.unwrap_err().join("\n");
        assert!(err.contains(want), "missing {want:?} in: {err}");
    }

    #[test]
    fn publishes_a_catalog_and_a_manifest() {
        let (settings, first) = required();
        let json = long("0.02");
        let second = extended(&first, &json, 60);
        let env = Fake::new(settings);
        run(&env, Some(&second), Some(&json)).unwrap();
        let (active, manifest, catalog) = env.server();
        assert_eq!(active, "2.0");
        assert_eq!(manifest, Manifest::from_json(&json).unwrap());
        assert_eq!(catalog, Some(second));
        assert_eq!(env.get("catalog").unwrap(), "2");
        assert!(env.get("catalog_2_1").is_some());
        assert!(env.get("manifest_2_0_1").is_some());
        // What was there stays, for a rollback.
        assert_eq!(env.get("manifest_1"), Some(tools("0.01")));
        assert!(env.get("catalog_1").is_some());
        let log = env.log.borrow();
        let at = |what: &str| log.iter().position(|l| l.contains(what)).expect(what);
        assert!(at("verify L") < at("back up"));
        assert!(at("back up") < at("writing catalog 2"));
        assert!(at("catalog 2 is current") < at("propagate 61 true"));
        assert!(at("propagate") < at("writing generation 2.0"));
        // Only what is new is verified.
        assert!(!log[at("verify L")].contains("Personal-Tools-0.01"));
    }

    #[test]
    fn nothing_is_written_without_confirmation() {
        let (settings, first) = required();
        let json = tools("0.02");
        let second = extended(&first, &json, 0);
        let env = Fake::new(settings);
        let p = publication(Some(&second), Some(&json));
        publish(
            &env,
            &Publication {
                confirmed: false,
                ..p
            },
        )
        .unwrap();
        assert_eq!(env.writes.get(), 0);
        assert!(env.logged("would publish catalog 2"));
        assert!(env.logged("would activate generation 2.0"));
    }

    #[test]
    fn nothing_is_written_if_anything_is_wrong() {
        let (settings, first) = required();
        let json = tools("0.02");
        let env = Fake::new(settings);
        // One that is given has to be complete.
        fails(
            run(&env, Some(&first), Some(&json)),
            "is not in the catalog",
        );
        assert!(!env.logged("new in the catalog"));
        let second = extended(&first, &json, 0);
        *env.missing.borrow_mut() = vec![path("0.02")];
        fails(run(&env, Some(&second), Some(&json)), &path("0.02"));
        let mut p = publication(None, None);
        p.manifest = Some(Select::Existing("3"));
        fails(publish(&env, &p), "there is no generation 3");
        p.manifest = Some(Select::New {
            generation: "a_b",
            json: &json,
        });
        fails(publish(&env, &p), "invalid generation name");
        assert_eq!(env.writes.get(), 0);
    }

    /// Stop after every possible number of writes. Until the end the server has
    /// something consistent, and then it can be continued.
    #[test]
    fn can_be_interrupted_anywhere() {
        let (settings, first) = required();
        let json = long("0.02");
        let second = extended(&first, &json, 40);
        let zeroth = publish::backfill(&state(&legacy())).unwrap().catalog;
        for (settings, catalog) in [(settings, second), (legacy(), zeroth)] {
            // The first catalog alone, as in a migration; then the manifest too.
            let json = (settings.0["catalog_mode"] == "required").then_some(json.as_str());
            let env = Fake::new(settings.clone());
            run(&env, Some(&catalog), json).unwrap();
            let want = env.settings.borrow().clone();
            let writes = env.writes.get();
            assert!(writes >= 3);
            for n in 0..writes {
                let env = Fake::new(settings.clone());
                env.dies_after.set(Some(n));
                fails(run(&env, Some(&catalog), json), "connection lost");
                env.server();
                let before = env.settings.borrow().clone();

                env.dies_after.set(None);
                env.writes.set(0);
                // Nothing continues by itself if something would be reused.
                let current = before.0.get("catalog").map_or(0, |n| n.parse().unwrap());
                let reused = before.0.contains_key("manifest_2_0_parts")
                    || before.0.keys().any(|k| numbered(k) > Some(current));
                if reused {
                    run(&env, Some(&catalog), json).unwrap_err();
                    assert_eq!(*env.settings.borrow(), before, "after {n}");
                }
                resume(&env, Some(&catalog), json).unwrap_or_else(|e| panic!("after {n}: {e:?}"));
                assert_eq!(*env.settings.borrow(), want, "after {n}");
            }
        }
    }

    #[test]
    fn a_finished_publication_is_not_repeated() {
        let (settings, first) = required();
        let json = tools("0.02");
        let second = extended(&first, &json, 0);
        let env = Fake::new(settings);
        run(&env, Some(&second), Some(&json)).unwrap();
        env.writes.set(0);
        run(&env, Some(&second), Some(&json)).unwrap();
        assert!(env.logged("published already"));
        assert_eq!(env.writes.get(), 0);
    }

    #[test]
    fn errors_that_are_none_are_noticed() {
        // Each write is done, but the answer is lost, once or twice in a row.
        let (settings, first) = required();
        let json = long("0.02");
        let second = extended(&first, &json, 0);
        for lies in [1, 2, 100] {
            let env = Fake::new(settings.clone());
            env.lies.set(lies);
            let result = run(&env, Some(&second), Some(&json));
            if lies < 100 {
                result.unwrap();
                assert_eq!(env.server().0, "2.0");
            } else {
                // An update can't tell, so that is an error in the end.
                fails(result, "catalog: timed out");
            }
        }
    }

    #[test]
    fn a_manifest_brings_its_new_releases() {
        let (settings, first) = required();
        let json = tools("0.02");
        let want = extended(&first, &json, 0);
        let env = Fake::new(settings.clone());
        let mut dry = publication(None, Some(&json));
        dry.confirmed = false;
        publish(&env, &dry).unwrap();
        assert!(env.logged(&format!("new in the catalog: {}", path("0.02"))));
        assert!(env.logged("would publish catalog 2"));
        assert_eq!(env.writes.get(), 0);

        run(&env, None, Some(&json)).unwrap();
        // Only the new one is fetched, and it is there before it is selected.
        assert!(env.logged(&format!("verify {}", path("0.02"))));
        let log = env.log.borrow().clone();
        let at = |what: &str| log.iter().rposition(|l| l.contains(what)).expect(what);
        assert!(at("catalog 2 is current") < at("propagate 1 true"));
        assert!(at("propagate 1 true") < at("is active"));
        let (active, manifest, catalog) = env.server();
        assert_eq!(active, "2.0");
        assert_eq!(manifest, Manifest::from_json(&json).unwrap());
        assert_eq!(catalog, Some(want));
        let done = env.settings.borrow().clone();

        // Interrupted anywhere, and resumed with the same manifest.
        for n in 0..env.writes.get() {
            let env = Fake::new(settings.clone());
            env.dies_after.set(Some(n));
            fails(run(&env, None, Some(&json)), "connection lost");
            env.server();
            env.dies_after.set(None);
            env.writes.set(0);
            let resumed = Publication {
                resume: true,
                ..publication(None, Some(&json))
            };
            publish(&env, &resumed).unwrap();
            assert_eq!(*env.settings.borrow(), done, "after {n} writes");
            assert!(env.logged("propagate"), "after {n} writes");
        }

        // Going back needs nothing new.
        let env = Fake::new(done);
        let back = Publication {
            manifest: Some(Select::Existing("1")),
            ..publication(None, None)
        };
        publish(&env, &back).unwrap();
        assert!(!env.logged("new in the catalog"));
        assert_eq!(env.get("catalog").unwrap(), "2");
    }

    #[test]
    fn repairs_a_manifest_that_was_activated_by_hand() {
        let (mut settings, first) = required();
        let json = tools("0.02");
        settings.0.insert("manifest_2".into(), json.clone());
        settings.0.insert("active".into(), "2".into());
        let env = Fake::new(settings);
        let repair = Publication {
            manifest: Some(Select::Existing("2")),
            ..publication(None, None)
        };
        publish(&env, &repair).unwrap();
        let (active, _, catalog) = env.server();
        assert_eq!(active, "2");
        assert_eq!(catalog, Some(extended(&first, &json, 0)));
        env.writes.set(0);
        publish(&env, &repair).unwrap();
        assert!(env.logged("published already"));
        assert_eq!(env.writes.get(), 0);
    }

    /// Unlike for other manifests, `active` doesn't show that it was finished.
    #[test]
    fn a_repair_that_was_interrupted_is_checked_again() {
        let (mut settings, first) = required();
        let json = tools("0.02");
        settings.0.insert("manifest_2".into(), json.clone());
        settings.0.insert("active".into(), "2".into());
        let whole = extended(&first, &json, 0);
        for catalog in [None, Some(&whole)] {
            let repair = |resume| Publication {
                manifest: Some(Select::Existing("2")),
                resume,
                ..publication(catalog, None)
            };
            let env = Fake::new(settings.clone());
            env.slow.set(true);
            fails(publish(&env, &repair(false)), "not seen yet");
            // The pointer was switched.
            assert_eq!(env.get("catalog").unwrap(), "2");
            env.writes.set(0);
            fails(publish(&env, &repair(true)), "not seen yet");
            env.slow.set(false);
            env.log.borrow_mut().clear();
            publish(&env, &repair(true)).unwrap();
            assert!(env.logged(&format!("verify {}", path("0.02"))));
            assert!(env.logged("propagate 1 true"));
            assert_eq!(env.writes.get(), 0);

            // After every number of writes.
            for n in 0..3 {
                let env = Fake::new(settings.clone());
                env.dies_after.set(Some(n));
                fails(publish(&env, &repair(false)), "connection lost");
                env.dies_after.set(None);
                env.writes.set(0);
                publish(&env, &repair(true)).unwrap();
                assert!(env.logged("propagate 1 true"), "after {n} writes");
                assert_eq!(env.server().2.as_ref(), Some(&whole));
            }
        }
    }

    /// Although no release is missing, and nothing is to be written.
    #[test]
    fn an_active_manifest_that_is_wrong_is_not_published_already() {
        let (mut settings, first) = required();
        // Generation 1 is active, and matches the catalog but for one digest.
        let mut v: Value = serde_json::from_str(&tools("0.01")).unwrap();
        let ds = v["distributions"].as_array_mut().unwrap();
        let d = ds.iter_mut().find(|d| d["path"] == path("0.01").as_str());
        d.unwrap()["sha256"] = "1".repeat(64).into();
        let mut changed = settings.clone();
        changed.0.insert("manifest_1".into(), v.to_string());

        let mut gone = first.clone();
        let a = gone.artifacts.iter_mut().find(|a| a.path == path("0.01"));
        let a = a.unwrap();
        (a.backend, a.object, a.metadata) = (None, None, None);
        a.withdrawn = Some(catalog::Withdrawn {
            date: "2026-12-30".into(),
            category: catalog::Category::Other,
            note: None,
        });
        let packed = gone.pack(1, None).unwrap();
        let header = serde_json::to_string(&packed.header).unwrap();
        settings.0.insert(catalog::header_key(1), header);
        for (i, part) in packed.parts.iter().enumerate() {
            settings.0.insert(catalog::part_key(1, i), part.clone());
        }

        for (settings, want) in [(changed, "has sha256 111"), (settings, "is withdrawn")] {
            let json = settings.0["manifest_1"].clone();
            for resume in [false, true] {
                let existing = Select::Existing("1");
                let new = Select::New {
                    generation: "1",
                    json: &json,
                };
                for manifest in [existing, new] {
                    let env = Fake::new(settings.clone());
                    let again = Publication {
                        manifest: Some(manifest),
                        resume,
                        ..publication(None, None)
                    };
                    fails(publish(&env, &again), want);
                    assert!(!env.logged("published already"));
                    assert_eq!(env.writes.get(), 0);
                }
            }
        }
    }

    #[test]
    fn a_manifest_cannot_change_what_the_catalog_has() {
        let (settings, first) = required();
        let env = Fake::new(settings.clone());
        let refused = |env: &Fake, json: &str, want: &str| {
            fails(run(env, None, Some(json)), want);
            assert_eq!(env.writes.get(), 0);
        };
        // Other bytes at a path, along with a new release.
        let mut v: Value = serde_json::from_str(&tools("0.02")).unwrap();
        let old: Value = serde_json::from_str(&tools("0.01")).unwrap();
        let ds = |v: &Value| v["distributions"].as_array().unwrap().clone();
        let is_tools = |d: &&Value| d["path"].as_str() == Some(&path("0.01"));
        let mut changed = ds(&old).iter().find(is_tools).unwrap().clone();
        changed["sha256"] = "1".repeat(64).into();
        let (new, mut others): (Vec<_>, Vec<_>) = ds(&v)
            .into_iter()
            .partition(|d| d["path"].as_str() == Some(&path("0.02")));
        others.push(changed);
        v["distributions"] = others.into();
        refused(&env, &v.to_string(), "but");
        // A backend name that means something else in the catalog.
        v["distributions"] = new.into();
        let name = v["distributions"][0]["backend"]
            .as_str()
            .unwrap()
            .to_string();
        let mut elsewhere = v.clone();
        elsewhere["backends"][&name] = match &first.backends.get(&name) {
            Some(manifest::Backend::Kv { .. }) => json!({"type": "kv", "store": "other"}),
            _ => json!({"type": "http", "base_url": "https://github.com/other"}),
        };
        let json = publish::compact_manifest(&elsewhere.to_string()).unwrap();
        refused(&env, &json, "in the catalog; use another name");

        // Withdrawn releases don't come back.
        let mut gone = first.clone();
        let a = gone.artifacts.iter_mut().find(|a| a.path == path("0.01"));
        let a = a.unwrap();
        (a.backend, a.object, a.metadata) = (None, None, None);
        a.withdrawn = Some(catalog::Withdrawn {
            date: "2026-12-30".into(),
            category: catalog::Category::Other,
            note: None,
        });
        let env = Fake::new(settings);
        run(&env, None, Some(&tools("0.02"))).unwrap();
        env.writes.set(0);
        let gone = extended(&gone, &tools("0.02"), 0);
        run(&env, Some(&gone), None).unwrap();
        env.writes.set(0);
        let back = Publication {
            manifest: Some(Select::Existing("1")),
            ..publication(None, None)
        };
        fails(publish(&env, &back), "is withdrawn");
        assert_eq!(env.writes.get(), 0);
    }

    #[test]
    fn stops_if_someone_else_publishes() {
        let (settings, first) = required();
        let json = tools("0.02");
        let second = extended(&first, &json, 0);
        // Writes: header, part, two for the module index, `catalog`, manifest, `active`.
        for (after, key, value, writes, want) in [
            (1, "catalog_2_0", "x", 1, "catalog_2_0 exists already"),
            // Nothing refers to the catalog that is finished first.
            (1, "active", "3", 2, "active should be 1, but is 3"),
            (2, "catalog", "3", 2, "catalog should be 1, but is 3"),
            (3, "catalog", "3", 4, "catalog should be 1, but is 3"),
            (5, "manifest_2_0", "{}", 5, "manifest_2_0 exists already"),
            (6, "active", "3", 6, "active should be 1, but is 3"),
            (
                6,
                "catalog_mode",
                "legacy",
                6,
                "catalog_mode should be required",
            ),
        ] {
            let env = Fake::new(settings.clone());
            env.meddle.set(Some((after, key, value)));
            fails(run(&env, Some(&second), Some(&json)), want);
            assert_eq!(env.writes.get(), writes, "{want}");
        }

        // They have published the same, or something else, but not finished.
        let mut s = settings.clone();
        s.0.insert("catalog_2".into(), "{}".into());
        let env = Fake::new(s);
        fails(
            run(&env, Some(&second), None),
            "catalog 2: catalog_2 exists already",
        );
        fails(resume(&env, Some(&second), None), "with something else");
        let mut s = settings.clone();
        s.0.insert("catalog_2_7".into(), "{}".into());
        fails(
            resume(&Fake::new(s), Some(&second), None),
            "with something else",
        );
        assert_eq!(env.writes.get(), 0);
    }

    #[test]
    fn a_generation_name_is_used_once() {
        let (settings, first) = required();
        let json = tools("0.02");
        let second = extended(&first, &json, 0);
        let mut s = settings.clone();
        // With another number of entries, and so under another key.
        s.0.insert("manifest_2_0_parts".into(), "1".into());
        s.0.insert("manifest_2_0_0".into(), tools("0.01"));
        for resume in [false, true] {
            let env = Fake::new(s.clone());
            let p = publication(Some(&second), Some(&json));
            fails(
                publish(&env, &Publication { resume, ..p }),
                "generation 2.0: it exists",
            );
            assert_eq!(env.writes.get(), 0);
        }
    }

    #[test]
    fn generations_are_not_mistaken_for_parts() {
        let rename = |s: &mut Settings, name: &str, json: &str| {
            s.0.retain(|k, _| !k.starts_with("manifest_"));
            s.0.insert("active".into(), name.into());
            s.0.extend(publish::manifest_entries(name, json));
        };
        let (short, multiple) = (tools("0.02"), long("0.02"));
        let refused = "could be mistaken for parts of another";
        // The active generation, a new one, and whether that is fine.
        for (active, old, name, new, want) in [
            ("example", &short, "example.parts", &short, Some(refused)),
            ("example", &short, "example.parts", &multiple, Some(refused)),
            ("other", &short, "example.parts", &short, Some(refused)),
            ("example", &multiple, "example.parts", &short, Some("")),
            ("example", &multiple, "example.1", &short, Some("")),
            ("example.1", &short, "example", &multiple, Some("")),
            ("example", &short, "example.1", &short, None),
            ("example", &multiple, "example.7", &short, None),
            ("example.7", &short, "example", &multiple, None),
            ("example", &multiple, "example.1.0", &multiple, None),
        ] {
            let case = format!("{name} after {active}");
            let (mut settings, first) = required();
            rename(&mut settings, active, old);
            // So that the active manifest matches.
            let mut s = legacy();
            rename(&mut s, active, old);
            let catalog = extended(&first, old, 0);
            let env = Fake::new(s);
            env.settings.borrow_mut().0.extend(
                [("catalog", "1"), ("catalog_mode", "required")]
                    .map(|(k, v)| (k.to_string(), v.to_string())),
            );
            let packed = catalog.pack(1, None).unwrap();
            let header = serde_json::to_string(&packed.header).unwrap();
            env.settings
                .borrow_mut()
                .0
                .insert("catalog_1".into(), header);
            let part = packed.parts[0].clone();
            env.settings
                .borrow_mut()
                .0
                .insert("catalog_1_0".into(), part);
            let start = env.settings.borrow().clone();
            let before = env.server();

            let mut p = publication(None, None);
            p.manifest = Some(Select::New {
                generation: name,
                json: new,
            });
            if let Some(want) = want {
                fails(publish(&env, &p), want);
                p.resume = true;
                fails(publish(&env, &p), want);
                assert_eq!(env.writes.get(), 0, "{case}");
                continue;
            }
            // The active one stays readable after every write.
            publish(&env, &p).unwrap_or_else(|e| panic!("{case}: {e:?}"));
            assert_eq!(env.server().0, name);
            for n in 0..env.writes.get() {
                let env = Fake::new(start.clone());
                env.dies_after.set(Some(n));
                publish(&env, &p).unwrap_err();
                assert_eq!(env.server(), before, "{case}, after {n}");
                env.dies_after.set(None);
                env.writes.set(0);
                publish(&env, &Publication { resume: true, ..p }).unwrap();
                assert_eq!(env.server().0, name);
            }
        }

        // A part that an incomplete generation lacks is not free either.
        let mut s = legacy();
        s.0.insert("manifest_example_parts".into(), "3".into());
        let ignore = ["example".to_string()];
        let mut p = publication(None, None);
        (p.ignore, p.manifest) = (
            &ignore,
            Some(Select::New {
                generation: "example.1",
                json: &short,
            }),
        );
        fails(publish(&Fake::new(s), &p), refused);
    }

    /// A manifest with Personal-Tools at another place.
    fn at(json: &str, object: &str) -> String {
        let mut v: Value = serde_json::from_str(json).unwrap();
        v["distributions"][1]["object"] = object.into();
        publish::compact_manifest(&v.to_string()).unwrap()
    }

    /// What was verified: the object of each artifact.
    fn verified(env: &Fake) -> Vec<String> {
        let log = env.log.borrow();
        let objects = log.iter().filter_map(|l| l.strip_prefix("objects "));
        objects.map(String::from).collect()
    }

    #[test]
    fn legacy_mode_needs_the_locations_in_the_manifest() {
        let (mut settings, first) = required();
        settings.0.insert("catalog_mode".into(), "legacy".into());
        let json = tools("0.02");
        let second = extended(&first, &json, 0);
        let env = Fake::new(settings);
        run(&env, Some(&second), None).unwrap();
        assert_eq!(verified(&env), ["Personal-Tools-0.02.tar.gz"]);
        let settings = env.settings.into_inner();

        // Newly selected, elsewhere than the catalog says.
        let env = Fake::new(settings.clone());
        run(&env, None, Some(&at(&json, "b"))).unwrap();
        assert_eq!(verified(&env), ["b"]);
        assert!(!env.logged("propagate"));
        // Selected already, but it moves.
        let env = Fake::new(settings.clone());
        run(&env, None, Some(&at(&tools("0.01"), "b"))).unwrap();
        assert_eq!(verified(&env), ["b"]);
        // The catalog and the manifest have different places for it.
        let third = extended(&second, &tools("0.03"), 0);
        let env = Fake::new(settings.clone());
        run(&env, Some(&third), Some(&at(&tools("0.03"), "b"))).unwrap();
        assert_eq!(verified(&env), ["Personal-Tools-0.03.tar.gz", "b"]);
        // And the same place.
        let env = Fake::new(settings.clone());
        run(&env, Some(&third), Some(&tools("0.03"))).unwrap();
        assert_eq!(verified(&env), ["Personal-Tools-0.03.tar.gz"]);

        // If the catalog is what is served, only that matters.
        let mut settings = settings;
        settings.0.insert("catalog_mode".into(), "required".into());
        let env = Fake::new(settings);
        run(&env, None, Some(&at(&json, "b"))).unwrap();
        assert_eq!(verified(&env), ["Personal-Tools-0.02.tar.gz"]);
    }

    #[test]
    fn a_catalog_alone_propagates_too() {
        let (settings, first) = required();
        let second = extended(&first, &tools("0.02"), 0);
        let env = Fake::new(settings);
        let p = publication(Some(&second), None);
        publish(
            &env,
            &Publication {
                confirmed: false,
                ..p
            },
        )
        .unwrap();
        assert!(env.logged("would wait"));
        assert!(!env.logged("propagate 1"));

        // It fails after the switch, and then again.
        env.slow.set(true);
        fails(run(&env, Some(&second), None), "not seen yet");
        assert_eq!(env.get("catalog").unwrap(), "2");
        for _ in 0..2 {
            env.writes.set(0);
            env.log.borrow_mut().clear();
            fails(resume(&env, Some(&second), None), "not seen yet");
            // With the same artifacts as at first.
            assert!(env.logged("propagate 1 true"));
        }
        env.slow.set(false);
        env.log.borrow_mut().clear();
        resume(&env, Some(&second), None).unwrap();
        assert!(env.logged("propagate 1 true"));
        assert_eq!(env.writes.get(), 0);
    }

    #[test]
    fn a_manifest_waits_for_an_earlier_catalog() {
        let (settings, first) = required();
        let json = tools("0.02");
        let second = extended(&first, &json, 0);
        let env = Fake::new(settings);
        env.slow.set(true);
        fails(run(&env, Some(&second), None), "not seen yet");
        // Not activated either while the catalog may be missing somewhere.
        env.writes.set(0);
        fails(run(&env, None, Some(&json)), "not seen yet");
        fails(run(&env, Some(&second), Some(&json)), "not seen yet");
        assert_eq!((env.writes.get(), env.server().0.as_str()), (0, "1"));
        env.slow.set(false);
        env.log.borrow_mut().clear();
        run(&env, None, Some(&json)).unwrap();
        assert!(env.logged("propagate 1 true"));

        // Not for what the catalog before that has too, as in a rollback.
        let mut p = publication(None, None);
        p.manifest = Some(Select::Existing("1"));
        env.writes.set(0);
        env.log.borrow_mut().clear();
        publish(&env, &p).unwrap();
        assert_eq!(verified(&env), ["Personal-Tools-0.01.tar.gz"]);
        assert!(!env.logged("propagate"));
        // Nor once that is deleted, which is only done after propagation.
        for key in ["catalog_1", "catalog_1_0"] {
            env.settings.borrow_mut().0.remove(key);
        }
        p.manifest = Some(Select::Existing("2.0"));
        env.writes.set(0);
        publish(&env, &p).unwrap();
        assert!(!env.logged("propagate"));
    }

    #[test]
    fn a_lost_pointer_is_not_ignored() {
        let (mut s, first) = required();
        s.0.remove("catalog");
        let env = Fake::new(s);
        fails(run(&env, Some(&first), None), "but no catalog");
        let mut p = publication(None, None);
        (p.resume, p.manifest) = (true, Some(Select::Existing("1")));
        fails(publish(&env, &p), "but no catalog");
        // The same catalog can only be the right one.
        resume(&env, Some(&first), None).unwrap();
        assert_eq!(env.server().2, Some(first));
    }

    #[test]
    fn resuming_needs_no_more_space() {
        let (mut settings, first) = required();
        let json = long("0.02");
        let second = extended(&first, &json, 0);
        let env = Fake::new(settings.clone());
        run(&env, Some(&second), Some(&json)).unwrap();
        let entries = env.settings.borrow().0.len();
        for i in entries..catalog::MAX_ENTRIES {
            settings.0.insert(format!("other_{i}"), String::new());
        }
        let writes = env.writes.get();
        let env = Fake::new(settings);
        env.dies_after.set(Some(writes - 1));
        run(&env, Some(&second), Some(&json)).unwrap_err();
        env.dies_after.set(None);
        env.writes.set(0);
        resume(&env, Some(&second), Some(&json)).unwrap();
        assert_eq!(env.settings.borrow().0.len(), catalog::MAX_ENTRIES);
    }

    #[test]
    fn manifests_without_a_catalog() {
        let env = Fake::new(legacy());
        run(&env, None, Some(&tools("0.02"))).unwrap();
        assert_eq!(env.server().0, "2.0");
        assert!(env.logged(&format!("verify {}", path("0.02"))));
        assert!(!env.logged("propagate"));

        // Back again, if the bytes are still there.
        let mut p = publication(None, None);
        p.manifest = Some(Select::Existing("1"));
        env.writes.set(0);
        *env.missing.borrow_mut() = vec![path("0.01")];
        fails(publish(&env, &p), &path("0.01"));
        assert_eq!(env.writes.get(), 0);
        env.missing.borrow_mut().clear();
        publish(&env, &p).unwrap();
        assert_eq!((env.server().0.as_str(), env.writes.get()), ("1", 1));
    }

    #[test]
    fn verifies_what_moves() {
        let (settings, first) = required();
        let mut second = first.clone();
        second.moved = true;
        second.artifacts[1].object = Some("elsewhere".into());
        let env = Fake::new(settings.clone());
        run(&env, Some(&second), None).unwrap();
        assert!(env.logged(&format!("verify {}", path("0.01"))));
        // All of a backend, if that changes.
        let mut second = first.clone();
        second.moved = true;
        let Some(manifest::Backend::Http { base_url, .. }) = second.backends.get_mut("github")
        else {
            panic!("no backend");
        };
        base_url.push_str("/mirror");
        let env = Fake::new(settings);
        run(&env, Some(&second), None).unwrap();
        assert!(env.logged("verify L/LO/LOCAL/Foo-Bar-1.24.1.tar.gz"));
    }

    #[test]
    fn discards_only_what_is_unfinished() {
        let (settings, first) = required();
        let second = extended(&first, &tools("0.02"), 40);
        let interrupted = |settings: &Settings, c: &Catalog| {
            let env = Fake::new(settings.clone());
            env.dies_after.set(Some(2));
            run(&env, Some(c), None).unwrap_err();
            env.dies_after.set(None);
            env.writes.set(0);
            env
        };
        let env = interrupted(&settings, &second);
        discard(&env, false).unwrap();
        assert!(env.logged("would delete catalog_2_0"));
        assert_eq!(env.writes.get(), 0);
        discard(&env, true).unwrap();
        assert_eq!(*env.settings.borrow(), settings);
        // The header claims the number until the end.
        assert_eq!(env.log.borrow().last().unwrap(), "deleting catalog_2");
        discard(&env, true).unwrap();
        assert!(env.logged("there is no unfinished catalog"));

        // Without a pointer, only what must be the first one in legacy mode.
        let env = interrupted(&legacy(), &first);
        discard(&env, true).unwrap();
        assert_eq!(*env.settings.borrow(), legacy());
        let mut lost = settings.clone();
        lost.0.remove("catalog");
        let env = Fake::new(lost.clone());
        fails(discard(&env, true), "may have been lost");
        lost.0.insert("catalog_mode".into(), "legacy".into());
        lost.0.insert("catalog_2".into(), "{}".into());
        let env = Fake::new(lost);
        fails(discard(&env, true), "may have been lost");
        assert_eq!(env.writes.get(), 0);
    }

    #[test]
    fn stored_manifests_are_ascii() {
        let json = long("0.02");
        assert!(json.is_ascii());
        let entries = publish::manifest_entries("2.0", &json);
        assert_eq!(entries[0], ("manifest_2_0_parts".into(), "3".into()));
        assert_eq!(entries.len(), 4);
        let s = Settings(entries.into_iter().collect());
        let (m, text) = Manifest::load("2.0", |k| s.get(k)).unwrap();
        assert_eq!(text, json);
        assert_eq!(m.site.description, Some("é".repeat(3000)));
        assert_eq!(state(&required().0).mode, CatalogMode::Required);
    }
}
