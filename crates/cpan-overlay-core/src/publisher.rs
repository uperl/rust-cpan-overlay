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

use crate::catalog::{self, Catalog, Header};
use crate::manifest::{self, ACTIVE_KEY, Manifest};
use crate::publish::{self, Change, Settings, State, done, problems};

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

    /// Check that the bytes of all these artifacts are in place.
    fn verify(&self, artifacts: &Catalog) -> Result<(), Vec<String>>;
    /// Keep a copy of the settings before the first change.
    fn back_up(&self, settings: &Settings) -> Result<(), String>;
    /// Wait until a new catalog is seen everywhere, and check that these new
    /// artifacts are served if `served`.
    fn propagate(&self, artifacts: &Catalog, served: bool) -> Result<(), Vec<String>>;
    /// Wait a moment before trying again.
    fn pause(&self);
    fn say(&self, message: &str);
}

/// What to publish.
#[derive(Debug, Clone, Copy, Default)]
pub struct Publication<'a> {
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

    // The parts that are done already, as after an interruption.
    let catalog = new.catalog.filter(|c| state.catalog.as_ref() != Some(*c));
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
    let generation = generation.filter(|g| *g != state.active);
    if catalog.is_none() && generation.is_none() {
        env.say("this is published already");
        return Ok(());
    }

    let checked = publish::check(
        &state,
        &Change {
            catalog,
            manifest: manifest.as_ref(),
            manifest_json: json,
        },
    );
    for note in &checked.notes {
        env.say(&format!("note: {note}"));
    }
    done(checked.problems)?;
    let prepared = catalog
        .map(|c| prepare(&settings, &state, c, new.resume))
        .transpose()?;

    let artifacts = additions(&state, new.catalog, manifest.as_ref());
    env.say(&format!(
        "verifying {} artifacts",
        artifacts.artifacts.len()
    ));
    env.verify(&artifacts)?;
    if !new.confirmed {
        if let Some((number, _)) = &prepared {
            env.say(&format!("would publish catalog {number}"));
        }
        if let Some(g) = generation {
            env.say(&format!("would activate generation {g}"));
        }
        return Ok(());
    }

    env.back_up(&settings).map_err(one)?;
    let mut pointers = Pointers::of(&settings);
    if let (Some((number, entries)), Some(catalog)) = (&prepared, catalog) {
        env.say(&format!("writing catalog {number}"));
        create_all(env, &settings, entries, new.resume)?;
        let now = env.list().map_err(one)?;
        pointers.check(&now)?;
        if stored(&now, *number)? != *catalog {
            return Err(one(format!("catalog {number} is not what was written")));
        }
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

    let Some(generation) = generation else {
        return Ok(());
    };
    if new.catalog.is_some() {
        // Again after an interruption, since it isn't known when that was.
        let served = state.mode == crate::CatalogMode::Required;
        env.propagate(&artifacts, served)?;
    }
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
        .filter(|k| numbered(k).is_some_and(|n| n > current))
        .collect();
    if keys.is_empty() {
        env.say("there is no unfinished catalog");
        return Ok(());
    }
    if current == 0 {
        // Nothing may be deleted if the pointer was lost instead.
        let legacy = settings.0.get(catalog::MODE_KEY).map(|m| m.trim()) == Some("legacy");
        if !legacy || keys.iter().any(|k| numbered(k) != Some(1)) {
            return Err(one(format!(
                "there is no {}, which may have been lost, so {} may be in use; see section 5.1 \
                 of the design",
                catalog::POINTER_KEY,
                keys[0]
            )));
        }
    }
    // The header claims the number, so it goes last.
    keys.sort_by_key(|k| (k.matches('_').count() == 1, k.to_string()));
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
    let rest = key.strip_prefix("catalog_")?;
    let (number, part) = rest.split_once('_').unwrap_or((rest, "0"));
    part.parse::<u32>().ok()?;
    number.parse().ok()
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

/// The artifacts whose bytes must be there now, though they may not have been
/// needed so far: new or moved ones, and those that `manifest` selects and the
/// active one doesn't.
fn additions(state: &State, catalog: Option<&Catalog>, manifest: Option<&Manifest>) -> Catalog {
    // Without a catalog, a manifest says where the bytes are.
    let from_manifest = |m: &Manifest| Catalog {
        catalog_version: catalog::CATALOG_VERSION,
        namespace: m.namespace.clone(),
        backends: m.backends.clone(),
        retired_backends: Default::default(),
        artifacts: m.releases().map(publish::artifact).collect(),
    };
    let active = &state.manifests[&state.active];
    let old = match (&state.catalog, catalog) {
        (Some(old), _) => Some(old.clone()),
        // The first catalog, so everything is new.
        (None, Some(_)) => None,
        (None, None) => Some(from_manifest(active)),
    };
    let mut new = match (catalog.or(state.catalog.as_ref()), manifest) {
        (Some(c), _) => c.clone(),
        (None, m) => from_manifest(m.unwrap_or(active)),
    };
    let backends = &new.backends;
    new.artifacts.retain(|a| {
        let known = old.as_ref().is_some_and(|old| {
            let backend = a.backend.as_ref();
            old.artifact_by_path(&a.path) == Some(a)
                && backend.is_none_or(|b| old.backends.get(b) == backends.get(b))
        });
        let selected = manifest.is_some_and(|m| m.distribution_by_path(&a.path).is_some())
            && active.distribution_by_path(&a.path).is_none();
        a.withdrawn.is_none() && (!known || selected)
    });
    new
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

fn one(problem: impl Into<String>) -> Vec<String> {
    vec![problem.into()]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CatalogMode, load_catalog};
    use serde_json::{Value, json};
    use std::cell::{Cell, RefCell};

    /// A Config Store that behaves like Fastly's, and can fail.
    #[derive(Default)]
    struct Fake {
        settings: RefCell<Settings>,
        /// Fail for good after this many writes.
        dies_after: Cell<Option<usize>>,
        /// Report an error for the next writes, although they are done.
        lies: Cell<usize>,
        /// Do this to the settings after so many writes, as someone else.
        meddle: Cell<Option<(usize, &'static str, &'static str)>>,
        writes: Cell<usize>,
        missing: RefCell<Vec<String>>,
        log: RefCell<Vec<String>>,
    }

    impl Fake {
        fn new(settings: Settings) -> Self {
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

        fn logged(&self, what: &str) -> bool {
            self.log.borrow().iter().any(|l| l.contains(what))
        }

        fn get(&self, key: &str) -> Option<String> {
            self.settings.borrow().0.get(key).cloned()
        }

        /// What the server would do with these settings.
        fn server(&self) -> (String, Manifest, Option<Catalog>) {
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
            done(
                self.missing
                    .borrow()
                    .iter()
                    .filter(|m| paths.contains(m))
                    .cloned()
                    .collect(),
            )
        }
        fn back_up(&self, settings: &Settings) -> Result<(), String> {
            assert_eq!(self.writes.get(), 0, "changed before the backup");
            assert_eq!(*settings, *self.settings.borrow());
            self.note("back up".into());
            Ok(())
        }
        fn propagate(&self, new: &Catalog, served: bool) -> Result<(), Vec<String>> {
            self.note(format!("propagate {} {served}", new.artifacts.len()));
            Ok(())
        }
        fn pause(&self) {}
        fn say(&self, message: &str) {
            self.note(message.into());
        }
    }

    /// The sample manifest with Personal-Tools at another version, and a
    /// description that needs escaping.
    fn tools(version: &str) -> String {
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

    fn path(version: &str) -> String {
        format!("L/LO/LOCAL/Personal-Tools-{version}.tar.gz")
    }

    /// A manifest that needs several entries.
    fn long(version: &str) -> String {
        let mut v: Value = serde_json::from_str(&tools(version)).unwrap();
        v["site"]["description"] = "é".repeat(3000).into();
        publish::compact_manifest(&v.to_string()).unwrap()
    }

    /// An overlay with generation 1 in legacy mode, without a catalog.
    fn legacy() -> Settings {
        Settings::from_json(
            &json!({"active": "1", "catalog_mode": "legacy", "manifest_1": tools("0.01")})
                .to_string(),
        )
        .unwrap()
    }

    fn state(s: &Settings) -> State {
        State::load(s, &[]).unwrap()
    }

    /// An overlay with generation 1 and catalog 1.
    fn required() -> (Settings, Catalog) {
        let first = publish::backfill(&state(&legacy())).unwrap().catalog;
        let env = Fake::new(legacy());
        run(&env, Some(&first), None).unwrap();
        let mut s = env.settings.into_inner();
        s.0.insert("catalog_mode".into(), "required".into());
        (s, first)
    }

    /// `catalog` with the releases of a manifest, and padding for more parts.
    fn extended(catalog: &Catalog, json: &str, padding: usize) -> Catalog {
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

    fn publication<'a>(catalog: Option<&'a Catalog>, json: Option<&'a str>) -> Publication<'a> {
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
    fn fails(result: Result<(), Vec<String>>, want: &str) {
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
        fails(run(&env, None, Some(&json)), "is not in the catalog");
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
    fn stops_if_someone_else_publishes() {
        let (settings, first) = required();
        let json = tools("0.02");
        let second = extended(&first, &json, 0);
        // Writes: header, part, `catalog`, manifest, `active`.
        for (after, key, value, writes, want) in [
            (1, "catalog_2_0", "x", 1, "catalog_2_0 exists already"),
            // Nothing refers to the catalog that is finished first.
            (1, "active", "3", 2, "active should be 1, but is 3"),
            (2, "catalog", "3", 2, "catalog should be 1, but is 3"),
            (3, "manifest_2_0", "{}", 3, "manifest_2_0 exists already"),
            (4, "active", "3", 4, "active should be 1, but is 3"),
            (
                4,
                "catalog_mode",
                "legacy",
                4,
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
        second.artifacts[1].object = Some("elsewhere".into());
        let env = Fake::new(settings.clone());
        run(&env, Some(&second), None).unwrap();
        assert!(env.logged(&format!("verify {}", path("0.01"))));
        // All of a backend, if that changes.
        let mut second = first.clone();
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
