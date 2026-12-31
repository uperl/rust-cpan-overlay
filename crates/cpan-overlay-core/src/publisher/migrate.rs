//! Taking an overlay from manifests only to a required catalog, one step at a
//! time, and setting up a new one. See section 9.3 of
//! `docs/HISTORICAL-ARTIFACTS.md`.

use super::{
    Entries, Environment, Pointers, Publication, any_number, create, create_all, located, modules,
    numbered, one, prepare, stored, unfinished, update,
};
use crate::catalog::{self, Catalog};
use crate::manifest::{self, ACTIVE_KEY, Manifest};
use crate::modules::Modules;
use crate::publish::{self, Change, Settings, State, done};
use crate::published::CatalogMode;

/// How to migrate.
#[derive(Debug, Clone, Copy, Default)]
pub struct Migration<'a> {
    /// The first catalog, if it isn't the one that [`publish::backfill`] makes.
    pub catalog: Option<&'a Catalog>,
    /// Generations that can't be read.
    pub ignore: &'a [String],
    /// Continue to publish the first catalog after an interruption.
    pub resume: bool,
    /// Without it, only check whether the next step is possible.
    pub confirmed: bool,
}

/// Do the next step: set the mode to `legacy`, publish the first catalog, or set
/// the mode to `required`. Nothing that clients get changes before the last step,
/// and [`undo`] takes that back.
pub fn migrate(env: &impl Environment, how: &Migration) -> Result<(), Vec<String>> {
    let settings = env.list().map_err(one)?;
    let mode = settings.0.get(catalog::MODE_KEY).map(|m| m.trim());
    let published = settings.0.contains_key(catalog::POINTER_KEY);
    match (mode, published) {
        (Some("legacy"), false) => first_catalog(env, &settings, how),
        (Some("legacy"), true) => require(env, &settings, how),
        (_, true) => finish(env, &settings, how),
        // Then the pointer was lost, and `legacy` could bring back what was
        // withdrawn.
        (Some("required"), false) => Err(one(format!(
            "{} is required, but there is no {}; see section 5.1 of the design",
            catalog::MODE_KEY,
            catalog::POINTER_KEY
        ))),
        (_, false) => {
            State::load(&settings, how.ignore)?;
            env.say("step 1 of 3: allow archives without a catalog for now");
            if set_mode(env, &settings, "legacy", how.confirmed)? {
                env.say(
                    "next: wait 5 minutes for that to propagate, deploy a build that knows the \
                     catalog, and check that it works",
                );
            }
            Ok(())
        }
    }
}

fn first_catalog(
    env: &impl Environment,
    settings: &Settings,
    how: &Migration,
) -> Result<(), Vec<String>> {
    env.say("step 2 of 3: publish the first catalog, which isn't used yet");
    let made;
    let catalog = match how.catalog {
        Some(catalog) => catalog,
        None => {
            let mut readable = settings.clone();
            if how.resume {
                readable.0.retain(|k, _| numbered(k) != Some(1));
            }
            let state = State::load(&readable, how.ignore)?;
            made = publish::backfill(&state)?;
            for note in &made.notes {
                env.say(&format!("note: {note}"));
            }
            &made.catalog
        }
    };
    super::publish(
        env,
        &Publication {
            catalog: Some(catalog),
            manifest: None,
            ignore: how.ignore,
            resume: how.resume,
            confirmed: how.confirmed,
        },
    )?;
    if how.confirmed {
        env.say("next: run this again to use the catalog");
    }
    Ok(())
}

fn require(
    env: &impl Environment,
    settings: &Settings,
    how: &Migration,
) -> Result<(), Vec<String>> {
    env.say("step 3 of 3: use the catalog");
    let state = State::load(settings, how.ignore)?;
    let catalog = checked(&state)?;
    done(publish::against_releases(catalog, &state))?;
    env.say(&format!("verifying {} artifacts", catalog.artifacts.len()));
    env.verify(catalog)?;
    // Before it, `required` would have no effect, and later a withdrawal neither.
    env.knows_catalog(&format!(
        "{}/Never-Published-0.tar.gz",
        manifest::author_dir(&catalog.namespace)
    ))?;
    if !how.confirmed {
        env.say(&format!("would set {} to required", catalog::MODE_KEY));
        return Ok(());
    }
    // It isn't known when the catalog was published. Without it, archives would
    // be 503s.
    env.propagate(catalog, false)?;
    set_mode(env, settings, "required", true)?;
    env.propagate(catalog, true).map_err(|mut p| {
        p.push("the catalog is used now; if this can't be solved soon, undo the migration".into());
        p
    })?;
    env.say("the migration is complete");
    Ok(())
}

/// It is migrated already, but it may not be known whether that works.
fn finish(env: &impl Environment, settings: &Settings, how: &Migration) -> Result<(), Vec<String>> {
    let state = State::load(settings, how.ignore)?;
    let catalog = checked(&state)?;
    env.say("the catalog is used already");
    if settings.0.get(catalog::MODE_KEY).map(|m| m.trim()) != Some("required") {
        // Which changes nothing, but is easier to understand.
        set_mode(env, settings, "required", how.confirmed)?;
    }
    if how.confirmed {
        env.propagate(catalog, true)?;
    }
    Ok(())
}

/// Go back to `legacy`, which ignores the catalog. Only possible until something
/// was withdrawn or moved. If it was done already, this waits and checks again.
pub fn undo(env: &impl Environment, ignore: &[String], confirmed: bool) -> Result<(), Vec<String>> {
    let settings = env.list().map_err(one)?;
    let state = State::load(&settings, ignore)?;
    let active = &state.manifests[&state.active];
    let served = located(active, |_| true);
    let gone = |catalog: &Catalog| -> Vec<String> {
        let paths = catalog.artifacts.iter().map(|a| a.path.clone());
        paths
            .filter(|path| active.distribution_by_path(path).is_none())
            .collect()
    };
    let wait = |gone: &[String]| {
        let gone: Vec<&str> = gone.iter().map(String::as_str).collect();
        env.propagate_undo(&served, &gone)
    };
    if state.mode == CatalogMode::Legacy {
        env.say("the catalog is not used");
        return match &state.catalog {
            // It may not be known whether that is seen everywhere.
            Some(catalog) if confirmed => wait(&gone(catalog)),
            _ => Ok(()),
        };
    }
    // Whatever else is wrong, which may be the reason to go back.
    let catalog = state
        .catalog
        .as_ref()
        .ok_or_else(|| one("there is no catalog, so it isn't known what was withdrawn"))?;
    let mut p = Vec::new();
    for a in catalog.artifacts.iter().filter(|a| a.withdrawn.is_some()) {
        p.push(format!(
            "{} is withdrawn, and would be served again",
            a.path
        ));
    }
    if catalog.moved {
        // Whether or not a manifest is left that has an old location.
        p.push("archives were moved to other storage, which only the catalog knows".into());
    }
    for (generation, m) in &state.manifests {
        for d in m.releases() {
            let Some(a) = catalog.artifact_by_path(&d.path) else {
                continue;
            };
            let (Some(backend), Some(object)) = (&a.backend, &a.object) else {
                continue; // Reported above.
            };
            let now = manifest::place(&catalog.backends, backend, object);
            let then = manifest::place(&m.backends, &d.backend, &d.object);
            if now != then {
                p.push(format!(
                    "{} was moved, but generation {generation} has its old location",
                    d.path
                ));
            }
        }
    }
    done(p)?;
    env.verify(&served)?;
    let gone = gone(catalog);
    for path in &gone {
        env.say(&format!("note: {path} will be a 404"));
    }
    if set_mode(env, &settings, "legacy", confirmed)? {
        wait(&gone)?;
    }
    Ok(())
}

/// The current catalog, if everything matches.
fn checked(state: &State) -> Result<&Catalog, Vec<String>> {
    done(publish::check(state, &Change::default()).problems)?;
    state
        .catalog
        .as_ref()
        .ok_or_else(|| one("there is no catalog"))
}

/// Change the mode, if that is `confirmed`. Returns whether it was.
fn set_mode(
    env: &impl Environment,
    settings: &Settings,
    mode: &str,
    confirmed: bool,
) -> Result<bool, Vec<String>> {
    let key = catalog::MODE_KEY;
    if !confirmed {
        env.say(&format!("would set {key} to {mode}"));
        return Ok(false);
    }
    env.back_up(settings).map_err(one)?;
    let mut pointers = Pointers::of(settings);
    pointers.check(&env.list().map_err(one)?)?;
    if settings.0.contains_key(key) {
        update(env, key, mode)?;
    } else {
        create(env, key, mode, false)?;
    }
    pointers.mode = Some(mode.to_string());
    pointers.check(&env.list().map_err(one)?)?;
    env.say(&format!("{key} is {mode}"));
    Ok(true)
}

/// Set up a new overlay with its first manifest, given as
/// [compact](publish::compact_manifest) JSON, and a catalog that is required.
pub fn init(
    env: &impl Environment,
    generation: &str,
    json: &str,
    resume: bool,
    confirmed: bool,
) -> Result<(), Vec<String>> {
    if !manifest::valid_generation(generation) || generation.ends_with(".parts") {
        return Err(one(format!("invalid generation name {generation:?}")));
    }
    // As it would be migrated.
    let manifest = publish::manifest_entries(generation, json);
    let mut new = Settings::default();
    new.0.extend(manifest.iter().cloned());
    new.0.insert(ACTIVE_KEY.into(), generation.into());
    new.0.insert(catalog::MODE_KEY.into(), "legacy".into());
    let state = State::load(&new, &[])?;
    let catalog = publish::backfill(&state)?.catalog;
    let (_, parts) = prepare(&new, &state, &catalog, false)?;
    // Everything is from this manifest, so nothing can be missing.
    let index = Modules::collect(&catalog, &state.sources(None))?;

    // Nothing is served before `active` is there.
    let mut entries: Entries = vec![(catalog::MODE_KEY.into(), "required".into())];
    entries.extend(parts);
    entries.push((catalog::POINTER_KEY.into(), "1".into()));
    entries.extend(manifest);
    let active = (ACTIVE_KEY.to_string(), generation.to_string());
    let mut all = entries.clone();
    all.extend(index.entries(1, 0..0));
    all.push(active.clone());

    let settings = env.list().map_err(one)?;
    let other = |k: &&String| {
        (k.starts_with("manifest_")
            || any_number(k).is_some()
            || [ACTIVE_KEY, catalog::MODE_KEY, catalog::POINTER_KEY].contains(&k.as_str()))
            && !all.iter().any(|(new, _)| new == *k)
    };
    if let Some(key) = settings.0.keys().find(other) {
        return Err(one(format!(
            "this is not a new overlay: there is {key} already"
        )));
    }
    unfinished(&settings, &all, false, resume).map_err(one)?;
    let count = |new: &Entries| {
        let mut keys = settings.clone();
        keys.0.extend(new.iter().cloned());
        keys.0.len()
    };
    // Only the index can be left out.
    let fits = count(&all) <= catalog::MAX_ENTRIES;
    let needed: Entries = entries.iter().cloned().chain([active.clone()]).collect();
    if count(&needed) > catalog::MAX_ENTRIES {
        return Err(one(format!(
            "this needs {} Config Store entries, but the limit is {}",
            count(&needed),
            catalog::MAX_ENTRIES
        )));
    }

    if !fits {
        env.say(
            "note: the catalog gets no module index: it doesn't fit into the Config Store; make \
             space and use the index command afterwards",
        );
    }

    env.say(&format!("verifying {} artifacts", catalog.artifacts.len()));
    env.verify(&catalog)?;
    if !confirmed {
        let number = if fits { all.len() } else { needed.len() };
        env.say(&format!("would write {number} settings"));
        return Ok(());
    }
    env.back_up(&settings).map_err(one)?;
    create_all(env, &settings, &entries, resume)?;
    let now = env.list().map_err(one)?;
    let written = Manifest::load(generation, |key| now.get(key)).map_err(one)?;
    if stored(&now, 1)? != catalog || written.1 != json {
        return Err(one("the settings are not what was written"));
    }
    if fits {
        modules::write_if_possible(env, 1, Some(&index));
    }
    create_all(env, &settings, &vec![active], resume)?;
    let now = env.list().map_err(one)?;
    if now.0.get(ACTIVE_KEY).map(String::as_str) != Some(generation) {
        return Err(one(format!("{ACTIVE_KEY} is not what was written")));
    }
    env.say(&format!("generation {generation} is active"));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::tests::*;
    use super::*;
    use crate::catalog::{Category, Withdrawn};
    use crate::publisher::edit;

    fn how(confirmed: bool) -> Migration<'static> {
        Migration {
            confirmed,
            ..Migration::default()
        }
    }

    /// Generation 1 is historical, 2 is active; from before there were modes.
    fn old() -> Settings {
        let mut s = legacy();
        s.0.remove("catalog_mode");
        s.0.insert("manifest_2".into(), tools("0.02"));
        s.0.insert("active".into(), "2".into());
        s
    }

    fn step(env: &Fake) {
        env.writes.set(0);
        env.log.borrow_mut().clear();
        migrate(env, &how(true)).unwrap();
    }

    #[test]
    fn migrates_in_three_steps() {
        let env = Fake::new(old());
        // Without confirmation, nothing happens at any step.
        let dry = |env: &Fake, want: &str| {
            let before = env.settings.borrow().clone();
            migrate(env, &how(false)).unwrap();
            assert!(env.logged(want), "{want}");
            assert_eq!(*env.settings.borrow(), before);
        };

        dry(&env, "would set catalog_mode to legacy");
        step(&env);
        assert_eq!(env.get("catalog_mode").unwrap(), "legacy");
        assert_eq!(env.writes.get(), 1);
        assert_eq!(env.server().2, None);

        dry(&env, "would publish catalog 1");
        step(&env);
        assert_eq!(env.get("catalog").unwrap(), "1");
        // Not used yet.
        assert_eq!(env.get("catalog_mode").unwrap(), "legacy");
        assert_eq!(env.server().2, None);

        dry(&env, "would set catalog_mode to required");
        step(&env);
        let catalog = env.server().2.unwrap();
        assert_eq!(catalog.artifacts.len(), 3);
        assert!(catalog.artifact_by_path(&path("0.01")).is_some());
        // Only after waiting for the catalog, and then all of it is checked.
        let log = env.log.borrow().clone();
        let at = |what: &str| log.iter().position(|l| l == what).expect(what);
        assert!(at("propagate 3 false") < at("catalog_mode is required"));
        assert!(at("catalog_mode is required") < at("propagate 3 true"));

        // Again, as after an interruption.
        step(&env);
        assert!(env.logged("used already"));
        assert!(env.logged("propagate 3 true"));
        assert_eq!(env.writes.get(), 0);
    }

    #[test]
    fn can_be_interrupted_anywhere() {
        let env = Fake::new(old());
        let mut want = Vec::new();
        for _ in 0..3 {
            want.push(env.settings.borrow().clone());
            env.writes.set(0);
            step(&env);
        }
        let done = env.settings.borrow().clone();
        for start in want {
            for n in 0..4 {
                let env = Fake::new(start.clone());
                env.dies_after.set(Some(n));
                let _ = migrate(&env, &how(true));
                if env.get("catalog_mode").is_some() {
                    env.server();
                }
                env.dies_after.set(None);
                for _ in 0..3 {
                    env.writes.set(0);
                    let resume = true;
                    migrate(
                        &env,
                        &Migration {
                            resume,
                            ..how(true)
                        },
                    )
                    .unwrap();
                }
                assert_eq!(*env.settings.borrow(), done);
            }
        }
    }

    #[test]
    fn the_catalog_is_only_used_if_everything_is_right() {
        let env = Fake::new(old());
        step(&env);
        step(&env);
        let ready = env.settings.into_inner();
        let fresh = || Fake::new(ready.clone());

        let env = fresh();
        env.old_build.set(true);
        fails(migrate(&env, &how(true)), "an old build");
        fails(migrate(&env, &how(false)), "an old build");
        assert_eq!(env.writes.get(), 0);
        // Also historical ones are looked at.
        let env = fresh();
        *env.missing.borrow_mut() = vec![path("0.01")];
        fails(migrate(&env, &how(true)), &path("0.01"));
        // The catalog isn't seen yet.
        let env = fresh();
        env.slow.set(true);
        fails(migrate(&env, &how(true)), "not seen yet");
        assert_eq!(*env.settings.borrow(), ready);
        // A generation that was added since, and dropped again.
        let mut s = ready.clone();
        s.0.insert("manifest_3".into(), tools("0.03"));
        let env = Fake::new(s);
        fails(
            migrate(&env, &how(true)),
            "0.03.tar.gz from generation 3 is not",
        );
        assert_eq!(env.writes.get(), 0);

        // Something was lost, which is no reason to use `legacy`.
        for (key, want) in [
            ("catalog", "but there is no catalog"),
            ("catalog_1", "is missing"),
        ] {
            let mut s = required().0;
            s.0.remove(key);
            if key == "catalog" {
                s.0.retain(|k, _| numbered(k).is_none());
            }
            let env = Fake::new(s);
            fails(migrate(&env, &how(true)), want);
            assert_eq!(env.writes.get(), 0);
        }
    }

    #[test]
    fn unreadable_generations_and_other_catalogs() {
        let mut s = old();
        s.0.insert("manifest_0".into(), "{}".into());
        s.0.insert("catalog_mode".into(), "legacy".into());
        let env = Fake::new(s);
        fails(migrate(&env, &how(true)), "generation 0: ");
        let ignore = ["0".to_string()];
        let how = Migration {
            ignore: &ignore,
            ..how(true)
        };
        // One that lacks a release, and one that has more.
        let full = publish::backfill(&State::load(&env.settings.borrow(), &ignore).unwrap());
        let full = full.unwrap().catalog;
        let mut less = full.clone();
        less.artifacts.retain(|a| a.path != path("0.01"));
        let catalog = Some(&less);
        fails(
            migrate(&env, &Migration { catalog, ..how }),
            "is not in the first catalog",
        );
        let more = extended(&full, &tools("0.00"), 0);
        let catalog = Some(&more);
        migrate(&env, &Migration { catalog, ..how }).unwrap();
        env.writes.set(0);
        migrate(&env, &how).unwrap();
        assert_eq!(env.server().2, Some(more));
    }

    #[test]
    fn can_be_undone_until_something_is_withdrawn_or_moved() {
        let env = Fake::new(old());
        for _ in 0..3 {
            step(&env);
        }
        let migrated = env.settings.into_inner();
        let env = Fake::new(migrated.clone());
        undo(&env, &[], false).unwrap();
        assert!(env.logged("would set catalog_mode to legacy"));
        assert!(env.logged(&format!("{} will be a 404", path("0.01"))));
        assert_eq!(env.writes.get(), 0);
        // It waits and checks after the change, and again if that failed.
        let waits = format!("propagate undo 2 [{:?}]", path("0.01"));
        assert!(!env.logged("propagate undo"));
        env.slow.set(true);
        fails(undo(&env, &[], true), "not seen yet");
        assert_eq!(env.server().2, None);
        let log = env.log.borrow().clone();
        let at = |what: &str| log.iter().position(|l| l == what).expect(what);
        assert!(at("catalog_mode is legacy") < at(&waits));
        env.slow.set(false);
        env.writes.set(0);
        env.log.borrow_mut().clear();
        undo(&env, &[], false).unwrap();
        assert!(!env.logged("propagate undo"));
        undo(&env, &[], true).unwrap();
        assert!(env.logged("the catalog is not used"));
        assert!(env.logged(&waits));
        assert_eq!(env.writes.get(), 0);
        // And then forward again.
        step(&env);
        assert_eq!(*env.settings.borrow(), migrated);

        // Also if something is wrong, but not if the old bytes are gone.
        let mut s = migrated.clone();
        s.0.insert("manifest_3".into(), tools("0.03"));
        s.0.insert("active".into(), "3".into());
        let env = Fake::new(s);
        fails(migrate(&env, &how(true)), "is not in the catalog");
        undo(&env, &[], true).unwrap();
        let env = Fake::new(migrated.clone());
        *env.missing.borrow_mut() = vec![path("0.02")];
        fails(undo(&env, &[], true), &path("0.02"));

        let state = State::load(&migrated, &[]).unwrap();
        let catalog = edit::current(&state).unwrap();
        let reason = Withdrawn {
            date: "2026-12-30".into(),
            category: Category::Other,
            note: None,
        };
        let withdrawn = edit::withdraw(catalog, &path("0.01"), &reason).unwrap();
        let mut moved = catalog.clone();
        moved.artifacts[1].object = Some("elsewhere".into());
        moved.moved = true;
        for (new, want) in [
            (withdrawn, "is withdrawn, and would"),
            (moved, "was moved, but"),
        ] {
            let env = Fake::new(migrated.clone());
            super::super::publish(&env, &publication(Some(&new), None)).unwrap();
            // The overlay is asked about the withdrawn artifact too.
            assert!(env.logged("propagate 1 true"));
            env.writes.set(0);
            fails(undo(&env, &[], true), want);
            assert_eq!(env.writes.get(), 0);
        }
    }

    #[test]
    fn a_move_is_remembered_without_a_manifest_that_shows_it() {
        let env = Fake::new(old());
        for _ in 0..3 {
            step(&env);
        }
        let migrated = env.settings.into_inner();
        let catalog = state(&migrated).catalog.unwrap();
        let relocate = |path: String| {
            let a = catalog.artifact_by_path(&path).unwrap();
            let object = a.object.clone().unwrap();
            edit::relocate(
                &catalog,
                &edit::Move {
                    which: edit::Selection::Paths(&[path]),
                    to: "new",
                    define: Some(
                        &serde_json::from_value(serde_json::json!({
                            "type": "http", "base_url": "https://new.example"
                        }))
                        .unwrap(),
                    ),
                    objects: &[(object, "x".to_string())].into(),
                },
            )
            .unwrap()
        };
        // One that only the catalog has, and one from a generation that is
        // deleted afterwards.
        let mut only = migrated.clone();
        only.0.remove("manifest_1");
        for (settings, path) in [(only, path("0.01")), (migrated.clone(), path("0.01"))] {
            let env = Fake::new(settings);
            let new = relocate(path);
            assert!(new.moved);
            super::super::publish(&env, &publication(Some(&new), None)).unwrap();
            env.settings.borrow_mut().0.remove("manifest_1");
            // Nor do later catalogs lose it, or need the earlier ones.
            let later = extended(&new, &tools("0.03"), 0);
            env.writes.set(0);
            super::super::publish(&env, &publication(Some(&later), None)).unwrap();
            let is_old = |k: &str| matches!(numbered(k), Some(1 | 2));
            env.settings.borrow_mut().0.retain(|k, _| !is_old(k));
            env.writes.set(0);
            fails(undo(&env, &[], true), "were moved to other storage");
            let mut forgets = later.clone();
            forgets.moved = false;
            let publication = publication(Some(&forgets), None);
            fails(
                super::super::publish(&env, &publication),
                "moved must stay true",
            );
            assert_eq!(env.writes.get(), 0);
        }
    }

    #[test]
    fn nothing_moves_in_legacy_mode_however_it_is_published() {
        let env = Fake::new(old());
        step(&env);
        step(&env);
        let catalog = state(&env.settings.borrow()).catalog.unwrap();
        env.writes.set(0);
        let refused = |new: &Catalog, want: &str| {
            let publication = publication(Some(new), None);
            fails(super::super::publish(&env, &publication), want);
            assert_eq!(env.writes.get(), 0);
        };
        // Another object, another place for its metadata, and another place for
        // everything in a backend, with the same names.
        let mut object = catalog.clone();
        object.artifacts[0].object = Some("elsewhere".into());
        let mut base = catalog.clone();
        for b in base.backends.values_mut() {
            match b {
                manifest::Backend::Http { base_url, .. } => base_url.push_str("/elsewhere"),
                manifest::Backend::Kv { store } => store.push_str("-elsewhere"),
            }
        }
        for mut new in [object, base] {
            refused(&new, "so moved must be true");
            new.moved = true;
            refused(&new, "still use the old locations");
        }
        // More artifacts are fine.
        let new = extended(&catalog, &tools("0.03"), 0);
        super::super::publish(&env, &publication(Some(&new), None)).unwrap();
    }

    #[test]
    fn a_catalog_that_is_not_used_is_not_edited() {
        let mut s = required().0;
        edit::current(&state(&s)).unwrap();
        s.0.insert("catalog_mode".into(), "legacy".into());
        edit::current(&state(&s)).unwrap_err();
        edit::current(&state(&legacy())).unwrap_err();
    }

    #[test]
    fn sets_up_a_new_overlay() {
        let mut others = Settings::default();
        others.0.insert("unrelated".into(), "x".into());
        for json in [tools("0.01"), long("0.01")] {
            let env = Fake::new(others.clone());
            init(&env, "1", &json, false, false).unwrap();
            assert_eq!(env.writes.get(), 0);
            init(&env, "1", &json, false, true).unwrap();
            let (active, manifest, catalog) = env.server();
            assert_eq!(active, "1");
            assert_eq!(manifest, Manifest::from_json(&json).unwrap());
            assert_eq!(catalog.unwrap().artifacts.len(), 2);
            let want = env.settings.borrow().clone();

            for n in 0..env.writes.get() {
                let env = Fake::new(others.clone());
                env.dies_after.set(Some(n));
                fails(init(&env, "1", &json, false, true), "connection lost");
                assert_eq!(env.get("active"), None);
                env.dies_after.set(None);
                env.writes.set(0);
                if n > 0 {
                    fails(init(&env, "1", &json, false, true), "resume it");
                    if n > 1 {
                        // More than the mode, which would be the same.
                        let other = tools("0.02");
                        init(&env, "1", &other, true, true).unwrap_err();
                    }
                    assert_eq!(env.writes.get(), 0);
                }
                init(&env, "1", &json, true, true).unwrap();
                assert_eq!(*env.settings.borrow(), want);
            }
        }

        // Not over an existing one.
        for s in [legacy(), required().0, old()] {
            let env = Fake::new(s);
            fails(
                init(&env, "9", &tools("0.01"), true, true),
                "not a new overlay",
            );
            assert_eq!(env.writes.get(), 0);
        }
        // Without distributions, as a start.
        let mut v: serde_json::Value = serde_json::from_str(&tools("0.01")).unwrap();
        v["distributions"] = serde_json::json!([]);
        let env = Fake::new(Settings::default());
        let json = publish::compact_manifest(&v.to_string()).unwrap();
        init(&env, "1", &json, false, true).unwrap();
        assert!(env.server().2.unwrap().artifacts.is_empty());
    }
}
