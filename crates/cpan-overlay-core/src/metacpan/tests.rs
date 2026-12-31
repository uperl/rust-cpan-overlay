use std::collections::BTreeMap;

use super::*;
use crate::index::{Index, merge};
use crate::manifest::Manifest;
use crate::modules::Source;

const URL: &str = "https://cpan.example.com/perl/";

/// `Foo-Bar` 1.24.1 is a patch, and `Personal-Tools` 0.01 is active. The catalog also
/// has versions 1.0 of `Old-Public`, which is public now, and of `Old-Secret`.
struct World {
    manifest: Manifest,
    catalog: Catalog,
    modules: Modules,
}

impl World {
    fn new() -> Self {
        let text = include_str!("../../tests/fixtures/manifest.json");
        let manifest = Manifest::from_json(text).unwrap();
        let mut all: Value = serde_json::from_str(text).unwrap();
        for name in ["Old-Public", "Old-Secret"] {
            all["distributions"].as_array_mut().unwrap().push(json!({
                "name": name, "kind": "personal", "version": "1.0",
                "path": format!("L/LO/LOCAL/{name}-1.0.tar.gz"),
                "backend": "github", "object": format!("{name}-1.0.tar.gz"),
                "provides": {name.replace('-', "::"): "1.0"},
                "sha256": "0".repeat(64), "md5": "1".repeat(32), "mtime": "2026-11-26",
            }));
        }
        let all = Manifest::from_json(&all.to_string()).unwrap();
        let catalog = Catalog {
            catalog_version: catalog::CATALOG_VERSION,
            namespace: "LOCAL".into(),
            backends: manifest.backends.clone(),
            retired_backends: Default::default(),
            moved: false,
            artifacts: all.releases().map(crate::publish::artifact).collect(),
        };
        let modules = Modules::collect(&catalog, &[Source::Manifest(&all)]).unwrap();
        World {
            manifest,
            catalog,
            modules,
        }
    }

    /// Ask with this query string, and with MetaCPAN's answers. Also returns what
    /// MetaCPAN was asked.
    fn ask(&self, name: &str, text: &str, replies: &[Reply]) -> (Result<Value, Failure>, Vec<Ask>) {
        let rows = "Foo::Bar 1.24 A/AU/AUTHOR/Foo-Bar-1.24.tar.gz\n\
                    Foo::Bar::Legacy 1 A/AU/AUTHOR/Foo-Bar-1.24.tar.gz\n\
                    Old::Public 2.0 A/AU/AUTHOR/Old-Public-2.0.tar.gz\n";
        let index = format!("Line-Count: 3\n\n{rows}");
        let upstream = Index::parse(&index).unwrap();
        let merged = merge(&upstream, &self.manifest).unwrap();
        let overlay = Overlay::new(&self.manifest, Some(&self.catalog), Some(&self.modules));
        let names = Names::new(&overlay, &upstream, &merged);
        let mut asked = Vec::new();
        let result = Call::new("GET", &format!("/v1/download_url/{name}"));
        let Call::DownloadUrl(name) = result else {
            panic!("{result:?}");
        };
        let result = query(name, text).and_then(|query| {
            download_url(&overlay, &names, &query, URL, |ask| {
                asked.push(ask.clone());
                Ok(replies[asked.len() - 1].clone())
            })
        });
        (result.map(|s| serde_json::from_str(&s).unwrap()), asked)
    }
}

fn reply(status: u16, body: Value) -> Reply {
    let body = body.to_string();
    Reply { status, body }
}

fn answer(distribution: &str, version: &str, status: &str) -> Value {
    json!({
        "checksum_sha256": "abc", "distribution": distribution, "status": status,
        "download_url": format!("https://example.com/{distribution}-{version}.tar.gz"),
        "release": format!("{distribution}-{version}"), "version": version, "more": "kept",
    })
}

fn hit(distribution: &str, version: &str, status: &str, module: Value) -> Value {
    let mut source = answer(distribution, version, status);
    source.as_object_mut().unwrap().remove("checksum_sha256");
    source["author"] = "AUTHOR".into();
    let module = json!({"_source": {"name": "Old::Public", "version": module}});
    json!({"_source": source, "inner_hits": {"module": {"hits": {"hits": [module]}}}})
}

fn found(hits: Vec<Value>) -> Reply {
    reply(
        200,
        json!({"timed_out": false, "_shards": {"failed": 0}, "hits": {"hits": hits}}),
    )
}

#[test]
fn releases_of_the_overlay() {
    let w = World::new();
    let sha256 = "2c26b46b68ffc68ff99b453c1d30413413422d706483bfa0f98a5e886266e7ae";
    for (name, version) in [
        ("Foo::Bar", ""),
        ("distribution/Foo-Bar", "version=%3E%3D1.01"),
    ] {
        let (got, asked) = w.ask(name, version, &[]);
        assert_eq!(
            got.unwrap(),
            json!({
                "checksum_sha256": sha256,
                "distribution": "Foo-Bar",
                "download_url":
                    "https://cpan.example.com/perl/authors/id/L/LO/LOCAL/Foo-Bar-1.24.1.tar.gz",
                "release": "Foo-Bar-1.24.1",
                "status": "latest",
                "version": "1.24.1",
            })
        );
        assert!(asked.is_empty());
    }
    let (got, asked) = w.ask("Old::Secret", "version===1.0", &[]);
    assert_eq!(
        got.unwrap(),
        json!({
            "checksum_md5": "1".repeat(32),
            "checksum_sha256": "0".repeat(64),
            "date": "2026-11-26T00:00:00",
            "distribution": "Old-Secret",
            "download_url":
                "https://cpan.example.com/perl/authors/id/L/LO/LOCAL/Old-Secret-1.0.tar.gz",
            "release": "Old-Secret-1.0",
            "status": "cpan",
            "version": "1.0",
        })
    );
    assert!(asked.is_empty());
    for name in ["Old::Secret", "distribution/Old-Secret", "Foo::Bar::Legacy"] {
        assert_eq!(w.ask(name, "", &[]), (Err(Failure::NotFound), vec![]));
    }
}

#[test]
fn public_answers_are_unchanged() {
    let w = World::new();
    let public = answer("Old-Public", "2.0", "latest");
    for (name, text, path) in [
        ("Old::Public", "", "download_url/Old::Public"),
        (
            "Old::Public",
            "version=%3E%3D+1.5,%3C3&x=y&dev=0",
            "download_url/Old::Public?version=%3E%3D1.5%2C%3C3",
        ),
        (
            "distribution/Old-Public",
            "dev=1&version===2.0",
            "download_url/distribution/Old-Public?version=%3D%3D2.0&dev=1",
        ),
        ("distribution/a%2Bb", "", "download_url/distribution/a%2Bb"),
    ] {
        let mut public = public.clone();
        if name.ends_with("%2Bb") {
            public["distribution"] = "a+b".into();
        }
        let (got, asked) = w.ask(name, text, &[reply(200, public.clone())]);
        assert_eq!(got.unwrap(), public);
        let path = path.into();
        assert_eq!(asked, [Ask { path, body: None }]);
    }
    let none = reply(404, json!({"code": 404, "message": "Not found"}));
    assert_eq!(w.ask("X", "", &[none]).0, Err(Failure::NotFound));
}

#[test]
fn a_search_decides() {
    let w = World::new();
    let old = answer("Old-Public", "0.9", "cpan");
    let sums = found(vec![json!({"_source": {"checksum_sha256": "def"}})]);
    // Not the active one, so the module's version counts.
    for (hits, want, requests) in [
        (
            vec![hit("Old-Public", "0.9", "cpan", json!("0.9"))],
            "Old-Public-1.0",
            2,
        ),
        (
            vec![hit("Old-Public", "0.9", "cpan", json!("1.1"))],
            "Old-Public-0.9",
            2,
        ),
        (
            vec![hit("Old-Public", "0.9", "cpan", Value::Null)],
            "Old-Public-1.0",
            2,
        ),
        // The first one is covered.
        (
            vec![
                hit("Foo-Bar", "3", "cpan", json!("3")),
                hit("Another", "1.5", "cpan", json!(2)),
            ],
            "Another-1.5",
            3,
        ),
    ] {
        let replies = [reply(200, old.clone()), found(hits), sums.clone()];
        let (got, asked) = w.ask("Old::Public", "version=%3C2.5", &replies);
        let got = got.unwrap();
        assert_eq!(got["release"], want);
        assert_eq!(asked.len(), requests, "{want}");
        match want {
            "Old-Public-0.9" => assert_eq!(got, old),
            "Another-1.5" => {
                assert_eq!(got["checksum_sha256"], "def");
                assert!(got.get("checksum_md5").is_none() && got.get("author").is_none());
                let body: Value = serde_json::from_str(asked[2].body.as_ref().unwrap()).unwrap();
                assert_eq!(
                    body["query"]["bool"]["must"],
                    json!([{"term": {"author": "AUTHOR"}}, {"term": {"name": "Another-1.5"}}])
                );
            }
            _ => assert_eq!(got["status"], "cpan"),
        }
        assert_eq!(asked[1].path, "file/_search");
        // Neither the names of covered distributions, nor of others here.
        let body = asked[1].body.as_ref().unwrap();
        for name in ["Foo", "Secret", "Personal", "LOCAL", "example"] {
            assert!(!body.contains(name), "{body}");
        }
    }
}

#[test]
fn searches_have_the_rules_of_metacpan() {
    let body = |text: &str| -> Value {
        let query = query(Name::Module("Foo".into()), text).unwrap();
        serde_json::from_str(&search(&query).body.unwrap()).unwrap()
    };
    let backpan = json!({"bool": {"must_not": [{"term": {"status": "backpan"}}]}});
    let released = json!({"term": {"maturity": "released"}});
    for (text, scored, filters) in [
        ("", true, vec![&backpan, &released]),
        ("version=1", true, vec![&backpan, &released]),
        ("version===1", true, vec![]),
        ("dev=1", false, vec![&backpan]),
        ("dev=1&version=<1", false, vec![&backpan]),
        ("dev=1&version===1", false, vec![]),
    ] {
        let v = body(text);
        assert_eq!(v["query"].get("function_score").is_some(), scored, "{text}");
        let found = match scored {
            true => &v["query"]["function_score"]["query"],
            false => &v["query"],
        };
        let must = found["bool"]["must"].as_array().unwrap();
        assert_eq!(must[1..].iter().collect::<Vec<_>>(), filters, "{text}");
        // It sorts by the same module that it finds.
        let module = &must[0]["nested"]["query"];
        let sort = &v["sort"][1]["module.version_numified"];
        assert_eq!(sort["nested"]["filter"], *module);
        let terms = module["bool"]["must"].to_string();
        for term in [
            r#"{"module.name":"Foo"}"#,
            "module.indexed",
            "module.authorized",
        ] {
            assert!(terms.contains(term), "{terms}");
        }
        assert_eq!(terms.contains("version_numified"), text.contains("version"));
    }
}

#[test]
fn unexpected_answers_are_errors() {
    let w = World::new();
    let good = answer("Old-Public", "0.9", "cpan");
    let edit = |field: &str, value: Value| {
        let mut v = good.clone();
        v[field] = value;
        reply(200, v)
    };
    let html = |status| Reply {
        status,
        body: "<html>".into(),
    };
    let good_hit = || hit("Old-Public", "0.9", "cpan", json!("0.9"));
    let mut no_module = good_hit();
    no_module["inner_hits"] = json!({});
    let mut no_url = good_hit();
    no_url["_source"]["download_url"] = Value::Null;
    let first = reply(200, good.clone());
    let covered = found(vec![hit("Another", "3", "cpan", json!("3"))]);
    let many = (0..MAX_HITS).map(|i| hit(&format!("D{i}"), "3", "cpan", json!("3")));
    for replies in [
        vec![html(200)],
        vec![html(404)],
        vec![reply(404, json!({"message": "Page not found"}))],
        vec![reply(500, json!({"code": 500}))],
        vec![reply(400, json!({"message": "Invalid version parameter"}))],
        vec![reply(302, json!({}))],
        vec![edit("status", "deleted".into())],
        vec![edit("distribution", Value::Null)],
        vec![edit("download_url", "".into())],
        vec![edit("version", json!([1]))],
        vec![first.clone(), html(200)],
        vec![first.clone(), reply(403, json!({"message": "no"}))],
        vec![first.clone(), reply(200, json!({"hits": {"hits": []}}))],
        vec![
            first.clone(),
            reply(
                200,
                json!({"timed_out": true, "_shards": {"failed": 0}, "hits": {"hits": []}}),
            ),
        ],
        vec![
            first.clone(),
            reply(
                200,
                json!({"timed_out": false, "_shards": {"failed": 1}, "hits": {"hits": []}}),
            ),
        ],
        vec![first.clone(), found(vec![no_module])],
        vec![first.clone(), found(vec![no_url])],
        vec![first.clone(), found(many.collect())],
        vec![first.clone(), covered.clone(), found(vec![])],
        vec![first.clone(), covered, reply(500, json!({}))],
    ] {
        let (got, asked) = w.ask("Old::Public", "version=0.5", &replies);
        let failure = got.unwrap_err();
        assert_eq!(failure.status(), 502, "{replies:?}: {failure}");
        assert_eq!(asked.len(), replies.len());
    }
    // About something else.
    let (got, _) = w.ask("distribution/Other", "", &[first]);
    assert_eq!(got.unwrap_err().status(), 502);
}

#[test]
fn queries() {
    let q = |text| query(Name::Module("Foo".into()), text);
    for (text, dev) in [
        ("", false),
        ("dev=0", false),
        ("dev=", false),
        ("dev=1", true),
    ] {
        let q = q(text).unwrap();
        assert_eq!((q.requirement, q.dev), (None, dev), "{text}");
    }
    for text in ["version=x", "version=1&version=2", "dev=1&dev=0"] {
        assert_eq!(q(text).unwrap_err().status(), 400, "{text}");
    }
    let failure = Failure::MetaCpan("details".into()).json();
    let failure: Value = serde_json::from_str(&failure).unwrap();
    assert_eq!(failure["code"], 502);
    assert!(!failure.to_string().contains("details"));
}

#[test]
fn stored_settings() {
    let w = World::new();
    let mut all: BTreeMap<String, String> = BTreeMap::new();
    all.insert("catalog_mode".into(), "required".into());
    all.insert("catalog".into(), "1".into());
    let packed = w.catalog.pack(1, None).unwrap();
    all.insert(
        "catalog_1".into(),
        serde_json::to_string(&packed.header).unwrap(),
    );
    for (i, part) in packed.parts.into_iter().enumerate() {
        all.insert(catalog::part_key(1, i), part);
    }
    let load =
        |all: &BTreeMap<String, String>| Stored::load(|key| Ok::<_, String>(all.get(key).cloned()));

    let without = load(&all);
    assert!(without.catalog.is_some() && without.modules.is_none());
    assert_eq!(without.problems, ["no module index: there is none"]);

    all.extend(w.modules.entries(1, 0..0));
    let whole = load(&all);
    assert_eq!(whole.problems, [""; 0]);
    assert_eq!(whole.modules, Some(w.modules.clone()));
    assert_ne!(whole.id, without.id);
    assert_eq!(load(&all).id, whole.id);

    // A correction: names that were cached with the old index don't belong to it.
    let mut corrected = w.manifest.clone();
    let Some(crate::manifest::Entry::Release(d)) = corrected.distributions.first_mut() else {
        panic!("the first one is a release");
    };
    d.provides.insert("Foo::New".into(), None);
    let sources = [Source::Manifest(&corrected), Source::Index(&w.modules)];
    let index = Modules::collect(&w.catalog, &sources).unwrap();
    let mut other = all.clone();
    other.extend(index.entries(1, 0..1));
    let other = load(&other);
    assert_eq!(other.modules, Some(index));
    assert_ne!(other.id, whole.id);

    all.insert("modules_1".into(), "nonsense".into());
    assert!(load(&all).problems[0].starts_with("no module index: modules_1"));
    all.remove("catalog");
    let none = load(&all);
    assert!(none.catalog.is_none() && none.problems[0].contains("catalog is missing"));
    all.insert("catalog_mode".into(), "legacy".into());
    assert_eq!(load(&all).problems, ["catalog_mode is legacy"]);
}
