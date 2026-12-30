//! Changes to a catalog that keep its history: withdrawing an artifact, and
//! moving artifacts to other storage. The result is published like any catalog.

use std::collections::{BTreeMap, BTreeSet};

use super::{one, stored};
use crate::catalog::{Catalog, Withdrawn};
use crate::manifest::{self, Backend};
use crate::publish::{Settings, State, problems};
use crate::published::CatalogMode;

/// The catalog to change. In legacy mode a withdrawal or a move would have no
/// effect, and it would make it unsafe to go on with the migration.
pub fn current(state: &State) -> Result<&Catalog, Vec<String>> {
    match &state.catalog {
        Some(catalog) if state.mode == CatalogMode::Required => Ok(catalog),
        _ => Err(one(
            "the catalog is not used yet; finish the migration first",
        )),
    }
}

/// Withdraw an artifact, or reword an earlier withdrawal. All of `withdrawn` is
/// public, and this can't be undone.
pub fn withdraw(
    catalog: &Catalog,
    path: &str,
    withdrawn: &Withdrawn,
) -> Result<Catalog, Vec<String>> {
    let mut new = catalog.clone();
    let a = new.artifacts.iter_mut().find(|a| a.path == path);
    let a = a.ok_or_else(|| one(format!("{path} is not in the catalog")))?;
    (a.backend, a.object, a.metadata) = (None, None, None);
    a.withdrawn = Some(withdrawn.clone());
    settle(catalog, new)
}

/// Which artifacts to move.
#[derive(Debug, Clone, Copy)]
pub enum Selection<'a> {
    /// All in this backend.
    Backend(&'a str),
    Paths(&'a [String]),
}

/// Where artifacts are now. The bytes must have been copied already.
#[derive(Debug, Clone, Copy)]
pub struct Move<'a> {
    pub which: Selection<'a>,
    /// The name of the backend, which the catalog may have already.
    pub to: &'a str,
    /// The backend, if it is new.
    pub define: Option<&'a Backend>,
    /// New names of objects by their old names, also for metadata documents.
    /// Others keep theirs.
    pub objects: &'a BTreeMap<String, String>,
}

/// Move artifacts, with their metadata. What is there already stays as it is, so
/// the result is the same catalog if there is nothing left to move.
pub fn relocate(catalog: &Catalog, change: &Move) -> Result<Catalog, Vec<String>> {
    let mut new = catalog.clone();
    let mut p = Vec::new();
    match (new.backends.get(change.to), change.define) {
        (None, Some(backend)) => {
            new.backends.insert(change.to.to_string(), backend.clone());
        }
        (None, None) => p.push(format!(
            "the catalog has no backend {}, so it must be defined",
            change.to
        )),
        (Some(old), Some(backend)) if old != backend => p.push(format!(
            "the catalog has another backend {} already",
            change.to
        )),
        (Some(_), _) => {}
    }
    match change.which {
        Selection::Backend(name) => {
            if name == change.to {
                p.push(format!("{name} is where the artifacts are already"));
            } else if !catalog.backends.contains_key(name)
                && !catalog.retired_backends.contains_key(name)
            {
                p.push(format!("the catalog has no backend {name}"));
            }
        }
        Selection::Paths(paths) => {
            for path in paths {
                match catalog.artifact_by_path(path) {
                    None => p.push(format!("{path} is not in the catalog")),
                    Some(a) if a.withdrawn.is_some() => p.push(format!("{path} is withdrawn")),
                    Some(_) => {}
                }
            }
        }
    }

    let mut used = BTreeSet::new();
    let mut moved = false;
    let mut rename = |object: &mut String| {
        if let Some((old, name)) = change.objects.get_key_value(object) {
            used.insert(old);
            *object = name.clone();
        }
    };
    for a in &mut new.artifacts {
        let selected = match change.which {
            Selection::Backend(name) => a.backend.as_deref() == Some(name),
            Selection::Paths(paths) => paths.contains(&a.path),
        };
        if !selected || a.backend.as_deref() == Some(change.to) {
            continue;
        }
        let Some(object) = &mut a.object else {
            continue;
        };
        moved = true;
        rename(object);
        if let Some(m) = &mut a.metadata {
            rename(&mut m.object);
        }
        a.backend = Some(change.to.to_string());
    }
    if moved {
        for old in change.objects.keys().filter(|o| !used.contains(o)) {
            p.push(format!("no artifact that is moved has the object {old}"));
        }
    }
    if !p.is_empty() {
        return Err(p);
    }
    if !moved {
        return Ok(catalog.clone());
    }
    settle(catalog, new)
}

/// The catalog before the current one, if it is still there.
pub fn previous(settings: &Settings, state: &State) -> Option<Catalog> {
    stored(settings, state.number.checked_sub(1)?).ok()
}

/// Like [`relocate`], to continue after an interruption. If the current catalog
/// is the result already, a KV backend that was moved may be gone from it, so
/// that is found out by moving the same in the previous one.
pub fn resume_relocate(
    settings: &Settings,
    state: &State,
    change: &Move,
) -> Result<Catalog, Vec<String>> {
    let current = current(state)?;
    relocate(current, change).or_else(|e| {
        let before = previous(settings, state).ok_or_else(|| e.clone())?;
        match relocate(&before, change) {
            Ok(new) if new == *current => Ok(new),
            _ => Err(e),
        }
    })
}

/// A place in storage that an artifact no longer has its archive or metadata in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Leftover {
    /// A URL, or a KV store and key.
    pub place: String,
    /// The paths of other artifacts that need it.
    pub used_by: Vec<String>,
}

/// What `new` has withdrawn or moved away from since `old`. Only delete what no
/// other artifact uses, by whatever backend name.
pub fn leftovers(old: &Catalog, new: &Catalog) -> Vec<Leftover> {
    let mut users: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for a in &new.artifacts {
        for place in new.places(a).into_iter().flatten() {
            users.entry(place).or_default().insert(a.path.clone());
        }
    }
    let mut left = BTreeSet::new();
    for a in &old.artifacts {
        let now = new.artifact_by_path(&a.path).map(|a| new.places(a));
        for place in old.places(a).into_iter().flatten() {
            if !now.iter().flatten().flatten().any(|p| *p == place) {
                left.insert(place);
            }
        }
    }
    left.into_iter()
        .map(|place| Leftover {
            used_by: users.remove(&place).into_iter().flatten().collect(),
            place,
        })
        .collect()
}

/// Other paths that serve the same bytes as this one, wherever they are stored.
pub fn same_bytes<'a>(catalog: &'a Catalog, path: &str) -> BTreeSet<&'a str> {
    let sha256 = catalog.artifact_by_path(path).map(|a| &a.sha256);
    let same = catalog
        .artifacts
        .iter()
        .filter(|a| a.path != path && a.withdrawn.is_none() && Some(&a.sha256) == sha256);
    same.map(|a| a.path.as_str()).collect()
}

/// Remove the backends that `new` no longer needs, but remember their origins, and
/// that something was moved.
fn settle(old: &Catalog, mut new: Catalog) -> Result<Catalog, Vec<String>> {
    let used = |c: &Catalog| -> BTreeSet<String> {
        c.artifacts
            .iter()
            .filter_map(|a| a.backend.clone())
            .collect()
    };
    for name in used(old).difference(&used(&new)) {
        new.backends.remove(name);
    }
    let mut p = Vec::new();
    let now = manifest::origins(&new.backends, &mut p);
    for (name, origin) in old.origins(&mut p) {
        if !now.contains_key(&name) {
            new.retired_backends.insert(name, origin);
        }
    }
    new.moved |= !new.moved_since(old).is_empty();
    new.validate().map_err(problems)?;
    new.check_successor(old).map_err(problems)?;
    Ok(new)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::Category;
    use serde_json::json;

    const FOO: &str = "L/LO/LOCAL/Foo-Bar-1.24.1.tar.gz";
    const TOOLS: &str = "L/LO/LOCAL/Personal-Tools-0.01.tar.gz";
    const WITHDRAWN: &str = "L/LO/LOCAL/Foo-Bar-1.24.0.tar.gz";

    /// Foo-Bar and its metadata are in `github`, the others in a KV store.
    fn sample() -> Catalog {
        Catalog::from_json(include_str!("../../tests/fixtures/catalog.json")).unwrap()
    }

    fn reason(note: &str) -> Withdrawn {
        Withdrawn {
            date: "2026-12-30".into(),
            category: Category::Legal,
            note: Some(note.into()),
        }
    }

    fn backend(url: &str) -> Backend {
        serde_json::from_value(json!({"type": "http", "base_url": url})).unwrap()
    }

    #[track_caller]
    fn fails(result: Result<Catalog, Vec<String>>, want: &str) {
        let err = result.unwrap_err().join("\n");
        assert!(err.contains(want), "missing {want:?} in: {err}");
    }

    #[test]
    fn withdraws_an_artifact() {
        let new = withdraw(&sample(), FOO, &reason("Use 1.25")).unwrap();
        let a = new.artifact_by_path(FOO).unwrap();
        assert_eq!(a.withdrawn, Some(reason("Use 1.25")));
        assert_eq!((&a.backend, &a.object, &a.metadata), (&None, &None, &None));
        // It was the last one in `github`.
        assert!(!new.backends.contains_key("github"));
        assert_eq!(new.retired_backends["github"], "https://github.com");
        // The other artifacts are the same.
        assert_eq!(new.artifacts[1..], sample().artifacts[1..]);

        let new = withdraw(&new, FOO, &reason("Use 1.26")).unwrap();
        assert_eq!(new.artifacts[0].withdrawn, Some(reason("Use 1.26")));
        // A backend that is still used stays.
        let new = withdraw(&sample(), TOOLS, &reason("x")).unwrap();
        assert_eq!(new.backends, sample().backends);
        assert!(new.retired_backends.is_empty());

        fails(
            withdraw(&sample(), "x", &reason("x")),
            "x is not in the catalog",
        );
        fails(withdraw(&sample(), FOO, &reason("a\nb")), "withdrawal note");
    }

    #[test]
    fn moves_a_backend() {
        let define = backend("https://new.example/files");
        let old = sample().artifacts[0].object.clone().unwrap();
        let objects = BTreeMap::from([(old.clone(), "Foo.tar.gz".to_string())]);
        let mut change = Move {
            which: Selection::Backend("github"),
            to: "new",
            define: Some(&define),
            objects: &objects,
        };
        let new = relocate(&sample(), &change).unwrap();
        let a = new.artifact_by_path(FOO).unwrap();
        assert_eq!(a.backend.as_deref(), Some("new"));
        assert_eq!(a.object.as_deref(), Some("Foo.tar.gz"));
        assert!(new.moved);
        // Metadata moves along, here under its old name.
        assert_eq!(a.metadata, sample().artifacts[0].metadata);
        assert_eq!(new.retired_backends["github"], "https://github.com");
        assert_eq!(new.backends["new"], define);
        assert_eq!(new.artifacts[1..], sample().artifacts[1..]);
        // Again, as when it is resumed.
        assert_eq!(relocate(&new, &change).unwrap(), new);

        change.to = "github";
        change.define = None;
        fails(
            relocate(&sample(), &change),
            "where the artifacts are already",
        );
        change.to = "nope";
        fails(relocate(&sample(), &change), "it must be defined");
        change.which = Selection::Backend("missing");
        fails(relocate(&sample(), &change), "has no backend missing");
        change.to = "local-kv";
        change.define = Some(&define);
        fails(
            relocate(&sample(), &change),
            "another backend local-kv already",
        );
    }

    #[test]
    fn moves_some_artifacts() {
        let none = BTreeMap::new();
        let paths = [TOOLS.to_string()];
        let mut change = Move {
            which: Selection::Paths(&paths),
            to: "github",
            define: None,
            objects: &none,
        };
        let new = relocate(&sample(), &change).unwrap();
        assert_eq!(new.artifacts[1].backend.as_deref(), Some("github"));
        assert_eq!(new.artifacts[2], sample().artifacts[2]);
        assert!(new.retired_backends.is_empty());
        assert_eq!(relocate(&new, &change).unwrap(), new);

        let objects = BTreeMap::from([("typo".to_string(), "x".to_string())]);
        change.objects = &objects;
        fails(relocate(&sample(), &change), "has the object typo");
        // To where another file is.
        let taken = sample().artifacts[0].object.clone().unwrap();
        let objects = BTreeMap::from([("Personal-Tools-0.01.tar.gz".to_string(), taken)]);
        change.objects = &objects;
        fails(
            relocate(&sample(), &change),
            "is also listed with another SHA-256",
        );

        change.objects = &none;
        let paths = [WITHDRAWN.to_string(), "x".to_string()];
        change.which = Selection::Paths(&paths);
        fails(relocate(&sample(), &change), "1.24.0.tar.gz is withdrawn");
        fails(relocate(&sample(), &change), "x is not in the catalog");
    }

    /// All in the KV store move; the catalog then has nothing about it.
    #[test]
    fn a_finished_move_from_kv_can_be_resumed() {
        use super::super::tests::{Fake, publication, required};
        use super::super::{Publication, publish};

        let (settings, _) = required();
        let env = Fake::new(settings);
        let now = || {
            let settings = env.settings.borrow().clone();
            let state = State::load(&settings, &[]).unwrap();
            (settings, state)
        };
        // Get everything into a KV store first.
        let none = BTreeMap::new();
        let kv = serde_json::from_value(json!({"type": "kv", "store": "s"})).unwrap();
        let paths: Vec<String> = {
            let (_, state) = now();
            let all = state.catalog.unwrap().artifacts;
            all.iter().map(|a| a.path.clone()).collect()
        };
        let into = Move {
            which: Selection::Paths(&paths),
            to: "old-kv",
            define: Some(&kv),
            objects: &none,
        };
        let new = relocate(current(&now().1).unwrap(), &into).unwrap();
        publish(&env, &publication(Some(&new), None)).unwrap();

        let define = backend("https://new.example/files");
        let change = Move {
            which: Selection::Backend("old-kv"),
            to: "new",
            define: Some(&define),
            objects: &none,
        };
        let new = relocate(&new, &change).unwrap();
        env.writes.set(0);
        env.slow.set(true);
        // The pointer was switched, but that isn't seen yet.
        publish(&env, &publication(Some(&new), None)).unwrap_err();
        env.slow.set(false);
        let (settings, state) = now();
        assert_eq!(state.catalog.as_ref(), Some(&new));
        fails(relocate(&new, &change), "has no backend old-kv");
        let again = resume_relocate(&settings, &state, &change).unwrap();
        assert_eq!(again, new);
        env.log.borrow_mut().clear();
        env.writes.set(0);
        let resumed = Publication {
            resume: true,
            ..publication(Some(&again), None)
        };
        publish(&env, &resumed).unwrap();
        assert!(env.logged(&format!("propagate {} true", paths.len())));
        assert_eq!(env.writes.get(), 0);

        // Not for another source, target or definition.
        let other = backend("https://other.example");
        for wrong in [
            Move {
                which: Selection::Backend("typo"),
                ..change
            },
            Move {
                to: "newer",
                ..change
            },
            Move {
                define: Some(&other),
                ..change
            },
        ] {
            resume_relocate(&settings, &state, &wrong).unwrap_err();
        }
        // Nor once the previous catalog is gone.
        let mut pruned = settings.clone();
        pruned.0.retain(|k, _| !k.starts_with("catalog_2"));
        fails(
            resume_relocate(&pruned, &state, &change),
            "has no backend old-kv",
        );
    }

    #[test]
    fn shared_storage_is_not_left_over() {
        // A copy of Foo-Bar at another path, through another name for the same
        // place, and with the same metadata.
        let mut both = sample();
        let place = "https://github.com/example/foo/releases/download/v1.24.1/";
        both.backends
            .insert("alias".into(), backend(&place.replace("/v1.24.1/", "")));
        let mut copy = both.artifacts[0].clone();
        const COPY: &str = "L/LO/LOCAL/Copy-1.0.tar.gz";
        (copy.name, copy.version, copy.path) = ("Copy".into(), "1.0".into(), COPY.into());
        copy.backend = Some("alias".into());
        copy.object = Some("v1.24.1/Foo-Bar-1.24.1.tar.gz".into());
        copy.metadata.as_mut().unwrap().object = "v1.24.1/Foo-Bar-1.24.1.json".into();
        both.artifacts.push(copy);
        both.validate().unwrap();

        let left = |used_by: &[&str]| {
            ["json", "tar.gz"].map(|ext| Leftover {
                place: format!("{place}Foo-Bar-1.24.1.{ext}"),
                used_by: used_by.iter().map(|p| p.to_string()).collect(),
            })
        };
        assert_eq!(same_bytes(&both, FOO), BTreeSet::from([COPY]));
        let one = withdraw(&both, FOO, &reason("x")).unwrap();
        assert_eq!(leftovers(&both, &one), left(&[COPY]));
        // The last one, whose bytes nothing has any more.
        assert!(same_bytes(&one, COPY).is_empty());
        let none = withdraw(&one, COPY, &reason("x")).unwrap();
        assert_eq!(leftovers(&one, &none), left(&[]));
        assert!(leftovers(&none, &none).is_empty());

        // The same if only one of them is moved.
        let paths = [FOO.to_string()];
        let define = backend("https://new.example");
        let mut change = Move {
            which: Selection::Paths(&paths),
            to: "new",
            define: Some(&define),
            objects: &BTreeMap::new(),
        };
        let new = relocate(&both, &change).unwrap();
        assert_eq!(leftovers(&both, &new), left(&[COPY]));
        // The bytes are the same wherever they are.
        assert_eq!(same_bytes(&new, FOO), BTreeSet::from([COPY]));
        // Another name for the same place is no move.
        let same = backend("https://github.com:443/");
        (change.to, change.define) = ("same", Some(&same));
        let new = relocate(&both, &change).unwrap();
        assert!(!new.moved);
        assert!(leftovers(&both, &new).is_empty());
    }

    #[test]
    fn a_retired_name_keeps_its_origin() {
        let none = BTreeMap::new();
        let gone = withdraw(&sample(), FOO, &reason("x")).unwrap();
        let other = backend("https://example.org");
        let same = backend("https://github.com/mirror");
        let paths = [TOOLS.to_string()];
        let mut change = Move {
            which: Selection::Paths(&paths),
            to: "github",
            define: Some(&other),
            objects: &none,
        };
        fails(relocate(&gone, &change), "backend github can't be both");
        change.define = Some(&same);
        relocate(&gone, &change).unwrap();
    }
}
