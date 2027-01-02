//! Make the first catalog of an overlay, check changes, and publish them. See
//! docs/HISTORICAL-ARTIFACTS.md.
//!
//!     fastly config-store-entry list --store-id=ID --json > settings.json
//!     alias catalog='cargo run -q -p cpan-overlay-core --example catalog --'
//!
//!     catalog backfill [--ignore GENERATION].. settings.json > catalog.json
//!     catalog verify [--kv STORE=DIR].. catalog.json
//!     catalog check [--ignore GENERATION].. [--catalog new.json]
//!         [--manifest new.json | --activate GENERATION] settings.json
//!     catalog publish [--ignore GENERATION].. [--kv STORE=DIR]..
//!         [--catalog new.json]
//!         [--manifest new.json --generation NEW | --activate GENERATION]
//!         [--url OVERLAY] [--wait SECONDS] [--resume]
//!         [--backup DIR --yes] STORE-ID
//!     catalog index [--ignore GENERATION].. [--kv STORE=DIR]..
//!         [--manifest old.json].. [--metadata document.json]..
//!         [--backup DIR --yes] STORE-ID
//!     catalog discard [--backup DIR --yes] STORE-ID
//!     catalog migrate [--catalog first.json | --undo] [PUBLISHING].. STORE-ID
//!     catalog init --manifest new.json --generation NEW [--kv STORE=DIR]..
//!         [--resume] [--backup DIR --yes] STORE-ID
//!     catalog withdraw --path PATH --category security|legal|other --date DATE
//!         [--note TEXT] [--public-text TEXT] [--still-available PATH]..
//!         [PUBLISHING].. STORE-ID
//!     catalog move --from BACKEND | --path PATH.. --to BACKEND
//!         [--define backend.json] [--objects names.json] [PUBLISHING].. STORE-ID
//!
//! The first three only read files. `backfill` lists every release in any manifest
//! generation, and stops if generations disagree about one. `verify` fetches every
//! archive and metadata document in a catalog, and compares digests. It needs
//! `curl`, and the bytes in a KV store as files in a directory, named by key.
//! `check` says whether an overlay may get a new catalog, a new manifest, or an
//! earlier one again.
//!
//! `publish` does all that with the Config Store itself, through the Fastly CLI.
//! With `--yes` it then saves a backup, writes the catalog, switches to it, waits
//! for it to propagate (300 seconds unless `--wait` says otherwise), and only then
//! switches the manifest. With `--url` it checks after the wait that the overlay
//! serves the new archives; that URL has the `path_prefix` if there is one. After an interruption, or if that check fails, repeat
//! the same command with `--resume`, or give up a catalog that isn't in use yet with
//! `discard`.
//!
//! It also waits after a catalog alone, before a manifest that selects releases
//! that the previous catalog doesn't have, and always if there is no previous one.
//! Use `--wait 0` if the catalog is known to have propagated.
//!
//! PUBLISHING stands for the options that these have in common with `publish`:
//! `--ignore`, `--kv`, `--url`, `--wait`, `--resume`, `--backup` and `--yes`.
//!
//! `publish` adds the new releases of a manifest to the catalog, unless `--catalog`
//! has the whole new one. `check` does the same.
//!
//! With each catalog, a module index is written, which says what every release in it
//! provides. The overlay will need that to find older releases by module; archives
//! don't depend on it. If it isn't known for a release, because its manifest is gone,
//! there is no index, and a note says so. `index` makes one for the current catalog,
//! or corrects it, from everything that is there and any `--manifest` or `--metadata`
//! that has the rest.
//!
//! `migrate` does the next step for an overlay without a catalog: allow that,
//! publish the first catalog, or use it, which needs `--url`. Run it again for each.
//! `--undo` stops using the catalog, unless something was withdrawn or moved, and
//! with `--url` checks that archives that only the catalog has are gone.
//! `init` sets up a new overlay in an empty Config Store.
//!
//! `withdraw` stops serving an archive, for good. It shows what will be public, and
//! only does it if `--public-text` repeats that, and `--still-available` names every
//! other path that has the same bytes. Afterwards it says what can be deleted from
//! storage, and what other archives still need. `move` is for bytes that have been copied to another
//! backend, which must be linked to the service. `--define` has the backend as in
//! a catalog, unless that has it already, and `--objects` maps old to new object
//! names, if they differ. Keep the old bytes until it is done.
//!
//! **Only one publisher may run at a time**, also when resuming or discarding.
//!
//! A generation that can't be read is an error. `--ignore` leaves it out, and
//! so any release that only it has.
//!
//! What to know is written to stderr. The exit status is 1 if anything is wrong.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cpan_overlay_core::catalog::{Artifact, Availability, Catalog, MAX_ENTRIES, Withdrawn};
use cpan_overlay_core::manifest::{Backend, Delivery, Manifest};
use cpan_overlay_core::mount::PREFIX_KEY;
use cpan_overlay_core::publish::{self, Change, Settings, State};
use cpan_overlay_core::publisher::edit::{self, Leftover, Move, Selection};
use cpan_overlay_core::publisher::migrate::{self, Migration};
use cpan_overlay_core::publisher::modules::{self, Given};
use cpan_overlay_core::publisher::{self, Environment, Publication, Select};
use cpan_overlay_core::redirect::{self, Hop, Reply, Url};
use cpan_overlay_core::release::Document;
use cpan_overlay_core::{Prefix, origin_url, sha256_hex};
use serde::de::DeserializeOwned;

const USAGE: &str = "usage:
  catalog backfill [--ignore GENERATION].. <settings.json>
  catalog verify [--kv STORE=DIR].. <catalog.json>
  catalog check [--ignore GENERATION].. [--catalog new.json]
      [--manifest new.json | --activate GENERATION] <settings.json>
  catalog publish [--ignore GENERATION].. [--kv STORE=DIR].. [--catalog new.json]
      [--manifest new.json --generation NEW | --activate GENERATION]
      [--url OVERLAY] [--wait SECONDS] [--resume] [--backup DIR --yes] <store-id>
  catalog index [--ignore GENERATION].. [--kv STORE=DIR].. [--manifest old.json]..
      [--metadata document.json].. [--backup DIR --yes] <store-id>
  catalog discard [--backup DIR --yes] <store-id>
  catalog migrate [--catalog first.json | --undo] [PUBLISHING].. <store-id>
  catalog init --manifest new.json --generation NEW [--kv STORE=DIR]..
      [--resume] [--backup DIR --yes] <store-id>
  catalog withdraw --path PATH --category security|legal|other --date YYYY-MM-DD
      [--note TEXT] [--public-text TEXT] [--still-available PATH]..
      [PUBLISHING].. <store-id>
  catalog move --from BACKEND | --path PATH.. --to BACKEND
      [--define backend.json] [--objects names.json] [PUBLISHING].. <store-id>
PUBLISHING is any of [--ignore GENERATION].. [--kv STORE=DIR].. [--url OVERLAY]
  [--wait SECONDS] [--resume] [--backup DIR --yes]";

/// The options of every command that changes an overlay.
const PUBLISHING: &[&str] = &[
    "--ignore", "--kv", "--url", "--wait", "--resume", "--backup", "--yes",
];

/// How many files `verify` fetches at once.
const FETCHES: usize = 4;
/// How often it tries to, and the largest file it accepts.
const TRIES: u64 = 3;
const MAX_BYTES: &str = "1073741824";

type Problems = Vec<String>;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(out) => {
            print!("{out}");
            ExitCode::SUCCESS
        }
        Err(problems) => {
            for p in problems {
                eprintln!("error: {p}");
            }
            ExitCode::FAILURE
        }
    }
}

/// Returns what goes to stdout.
fn run(args: &[String]) -> Result<String, Problems> {
    let usage = || vec![USAGE.to_string()];
    let (command, args) = args.split_first().ok_or_else(usage)?;
    let (own, common): (&[&str], &[&str]) = match command.as_str() {
        "backfill" => (&["--ignore"], &[]),
        "verify" => (&["--kv"], &[]),
        "check" => (&["--ignore", "--catalog", "--manifest", "--activate"], &[]),
        "publish" => (
            &["--catalog", "--manifest", "--generation", "--activate"],
            PUBLISHING,
        ),
        "discard" => (&["--backup", "--yes"], &[]),
        "index" => (
            &[
                "--ignore",
                "--kv",
                "--manifest",
                "--metadata",
                "--backup",
                "--yes",
            ],
            &[],
        ),
        "migrate" => (&["--catalog", "--undo"], PUBLISHING),
        // Nothing is served yet, so there is no overlay to check or wait for.
        "init" => (
            &[
                "--manifest",
                "--generation",
                "--kv",
                "--resume",
                "--backup",
                "--yes",
            ],
            &[],
        ),
        "withdraw" => (
            &[
                "--path",
                "--category",
                "--date",
                "--note",
                "--public-text",
                "--still-available",
            ],
            PUBLISHING,
        ),
        "move" => (
            &["--from", "--path", "--to", "--define", "--objects"],
            PUBLISHING,
        ),
        _ => return Err(usage()),
    };
    let mut options: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    let mut files = Vec::new();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if own.contains(&arg.as_str()) || common.contains(&arg.as_str()) {
            let value = match arg.as_str() {
                "--yes" | "--resume" | "--undo" => String::new(),
                _ => args.next().ok_or_else(usage)?.clone(),
            };
            options.entry(arg).or_default().push(value);
        } else if arg.starts_with('-') {
            return Err(usage());
        } else {
            files.push(arg);
        }
    }
    let [file] = files[..] else {
        return Err(usage());
    };
    let mut option = |name| options.remove(name).unwrap_or_default();

    let single = |mut values: Vec<String>| match values.len() {
        0 | 1 => Ok(values.pop()),
        _ => Err(usage()),
    };
    let mut stores = BTreeMap::new();
    for kv in option("--kv") {
        let (store, dir) = kv.split_once('=').ok_or_else(usage)?;
        stores.insert(store.to_string(), PathBuf::from(dir));
    }

    if own.contains(&"--yes") || !common.is_empty() {
        let confirmed = !option("--yes").is_empty();
        let fastly = Fastly {
            store_id: file.clone(),
            stores,
            backup: single(option("--backup"))?.map(PathBuf::from),
            url: single(option("--url"))?,
            wait: match single(option("--wait"))? {
                Some(s) => s.parse().map_err(|_| usage())?,
                None => 300,
            },
        };
        if confirmed && fastly.backup.is_none() {
            return Err(vec!["--yes needs --backup DIR".into()]);
        }
        if let Some(url) = &fastly.url {
            fastly.check_url(url)?;
        }
        let ignore = option("--ignore");
        let resume = !option("--resume").is_empty();
        let compact = |file: Option<String>| match file {
            Some(f) => publish::compact_manifest(&read(&f)?)
                .map(Some)
                .map_err(|e| vec![format!("{f}: {e}")]),
            None => Ok(None),
        };
        let publication = Publication {
            catalog: None,
            manifest: None,
            ignore: &ignore,
            resume,
            confirmed,
        };
        // A catalog that was changed, unless there is nothing left to do.
        let changed = |old: &Catalog, new: &Catalog| {
            if old == new && !resume {
                return Err(vec![
                    "the catalog is like this already; use --resume to check the overlay again"
                        .to_string(),
                ]);
            }
            let catalog = Some(new);
            publisher::publish(
                &fastly,
                &Publication {
                    catalog,
                    ..publication
                },
            )
        };
        match command.as_str() {
            "discard" => publisher::discard(&fastly, confirmed)?,
            "index" => {
                let mut manifests = Vec::new();
                for file in option("--manifest") {
                    let manifest = Manifest::from_json(&read(&file)?)
                        .map_err(|e| vec![format!("{file}: {e}")])?;
                    manifests.push((file, manifest));
                }
                let mut documents = Vec::new();
                for file in option("--metadata") {
                    let text = read(&file)?;
                    documents.push((file, text));
                }
                let given = Given {
                    manifests: &manifests,
                    documents: &documents,
                };
                modules::index(&fastly, &ignore, &given, confirmed)?;
            }
            "publish" => {
                let catalog = single(option("--catalog"))?;
                let catalog = catalog.map(|f| read_catalog(&f)).transpose()?;
                let json = compact(single(option("--manifest"))?)?;
                let new = single(option("--generation"))?;
                let old = single(option("--activate"))?;
                let manifest = match (&json, &new, &old) {
                    (Some(json), Some(generation), None) => Some(Select::New { generation, json }),
                    (None, None, Some(generation)) => Some(Select::Existing(generation)),
                    (None, None, None) if catalog.is_some() => None,
                    _ => return Err(usage()),
                };
                let catalog = catalog.as_ref();
                publisher::publish(
                    &fastly,
                    &Publication {
                        catalog,
                        manifest,
                        ..publication
                    },
                )?;
            }
            "migrate" => {
                let catalog = single(option("--catalog"))?;
                if option("--undo").is_empty() {
                    let catalog = catalog.map(|f| read_catalog(&f)).transpose()?;
                    let how = Migration {
                        catalog: catalog.as_ref(),
                        ignore: &ignore,
                        resume,
                        confirmed,
                    };
                    migrate::migrate(&fastly, &how)?;
                } else if catalog.is_some() {
                    return Err(usage());
                } else {
                    migrate::undo(&fastly, &ignore, confirmed)?;
                }
            }
            "init" => {
                let json = compact(single(option("--manifest"))?)?.ok_or_else(usage)?;
                let generation = single(option("--generation"))?.ok_or_else(usage)?;
                migrate::init(&fastly, &generation, &json, resume, confirmed)?;
            }
            "withdraw" => {
                let path = single(option("--path"))?.ok_or_else(usage)?;
                let category = single(option("--category"))?.ok_or_else(usage)?;
                let withdrawn = Withdrawn {
                    date: single(option("--date"))?.ok_or_else(usage)?,
                    category: serde_json::from_value(category.into()).map_err(|_| usage())?,
                    note: single(option("--note"))?,
                };
                let repeated = single(option("--public-text"))?;
                let (settings, state) = fastly.state(&ignore)?;
                let old = edit::current(&state)?;
                let new = edit::withdraw(old, &path, &withdrawn)?;
                let same = edit::same_bytes(&new, &path);
                for other in &same {
                    fastly.say(&format!("warning: {other} has the same bytes, and stays"));
                }
                let known = option("--still-available");
                let known: BTreeSet<&str> = known.iter().map(String::as_str).collect();
                if (confirmed || !known.is_empty()) && known != same {
                    return Err(vec![if same.is_empty() {
                        "no other path has the same bytes, so omit --still-available".into()
                    } else {
                        "withdraw the others with the same bytes too; until then, name exactly \
                         those with --still-available"
                            .into()
                    }]);
                }
                let text = withdrawn.to_string();
                fastly.say(&format!(
                    "everyone will be able to read this about {path}, and it can't be undone:\n\n  \
                     {text}\n"
                ));
                if confirmed && repeated.as_deref() != Some(&text) {
                    return Err(vec![
                        "repeat exactly that as --public-text if it is safe to publish".into(),
                    ]);
                }
                changed(old, &new)?;
                if confirmed {
                    fastly.say_leftovers(&settings, &state, &new);
                    fastly.say("if it had a secret in it, replace that: there may be copies");
                }
            }
            "move" => {
                let paths = option("--path");
                let from = single(option("--from"))?;
                let to = single(option("--to"))?.ok_or_else(usage)?;
                let define: Option<Backend> = read_json(single(option("--define"))?)?;
                let objects = read_json(single(option("--objects"))?)?.unwrap_or_default();
                let which = match &from {
                    Some(from) if paths.is_empty() => Selection::Backend(from),
                    None if !paths.is_empty() => Selection::Paths(&paths),
                    _ => return Err(usage()),
                };
                let (settings, state) = fastly.state(&ignore)?;
                let old = edit::current(&state)?;
                let change = Move {
                    which,
                    to: &to,
                    define: define.as_ref(),
                    objects: &objects,
                };
                let new = if resume {
                    edit::resume_relocate(&settings, &state, &change)?
                } else {
                    edit::relocate(old, &change)?
                };
                if matches!(new.backends.get(&to), Some(Backend::Http { .. })) {
                    fastly.say(&format!(
                        "note: the service needs a Fastly backend {to} before this"
                    ));
                }
                changed(old, &new)?;
                if confirmed {
                    fastly.say_leftovers(&settings, &state, &new);
                }
            }
            _ => return Err(usage()),
        }
        return Ok(if confirmed {
            "done\n"
        } else {
            "nothing was changed; use --yes\n"
        }
        .into());
    }

    if command == "verify" {
        return verify(&read_catalog(file)?, &stores);
    }

    let ignored = option("--ignore");
    let settings = Settings::from_json(&read(file)?).map_err(|e| vec![format!("{file}: {e}")])?;
    let state = State::load(&settings, &ignored)?;
    for generation in &ignored {
        eprintln!("note: ignoring generation {generation}, and any release that only it has");
    }
    if command == "backfill" {
        let made = publish::backfill(&state)?;
        notes(&made.notes);
        eprintln!(
            "{} artifacts from {} generations; run verify before publishing them",
            made.catalog.artifacts.len(),
            state.manifests.len()
        );
        let json = serde_json::to_string_pretty(&made.catalog).map_err(|e| vec![e.to_string()])?;
        return Ok(json + "\n");
    }

    let catalog = single(option("--catalog"))?
        .map(|f| read_catalog(&f))
        .transpose()?;
    let mut manifest_json = None;
    let manifest = match (single(option("--manifest"))?, single(option("--activate"))?) {
        (Some(_), Some(_)) => return Err(usage()),
        (Some(f), None) => {
            let problem = |e| vec![format!("{f}: {e}")];
            // As `publish` would store it.
            let json = publish::compact_manifest(&read(&f)?).map_err(problem)?;
            Some(Manifest::from_json(manifest_json.insert(json)).map_err(problem)?)
        }
        (None, Some(g)) => Some(
            state
                .manifests
                .get(&g)
                .ok_or_else(|| vec![format!("there is no generation {g}")])?
                .clone(),
        ),
        (None, None) => None,
    };
    // As `publish` would do it.
    let extended = match (&catalog, &state.catalog, &manifest) {
        (None, Some(current), Some(manifest)) => publish::extend(current, manifest)?,
        _ => None,
    };
    if let Some(extended) = &extended {
        for path in &extended.added {
            eprintln!("new in the catalog: {path}");
        }
        notes(&extended.notes);
    }
    let change = Change {
        catalog: catalog.as_ref().or(extended.as_ref().map(|e| &e.catalog)),
        manifest: manifest.as_ref(),
        manifest_json: manifest_json.as_deref(),
        // Only read when it is published.
        documents: &[],
    };
    let checked = publish::check(&state, &change);
    notes(&checked.notes);
    let needed = publish::documents_needed(&state, &change);
    for a in needed.must_agree.iter().chain(&needed.for_index) {
        eprintln!(
            "note: {}: only publish reads its metadata document, and compares it",
            a.path
        );
    }
    if !checked.problems.is_empty() {
        return Err(checked.problems);
    }
    Ok(format!(
        "ok: at most {} of {MAX_ENTRIES} Config Store entries\n",
        checked.entries
    ))
}

fn notes(notes: &[String]) {
    for n in notes {
        eprintln!("note: {n}");
    }
}

fn read(file: &str) -> Result<String, Problems> {
    std::fs::read_to_string(file).map_err(|e| vec![format!("{file}: {e}")])
}

fn read_json<T: DeserializeOwned>(file: Option<String>) -> Result<Option<T>, Problems> {
    file.map(|f| serde_json::from_str(&read(&f)?).map_err(|e| vec![format!("{f}: {e}")]))
        .transpose()
}

fn read_catalog(file: &str) -> Result<Catalog, Problems> {
    Catalog::from_json(&read(file)?).map_err(|e| vec![format!("{file}: {e}")])
}

/// A Config Store, through the Fastly CLI, which has the credentials.
struct Fastly {
    store_id: String,
    stores: BTreeMap<String, PathBuf>,
    backup: Option<PathBuf>,
    /// The overlay itself.
    url: Option<String>,
    wait: u64,
}

impl Fastly {
    /// Say so if `--url` seems to lack the prefix, before anything is changed. It
    /// isn't an error, as something in front of the overlay can add that.
    fn check_url(&self, url: &str) -> Result<(), Problems> {
        let settings = self.list().map_err(|e| vec![e])?;
        let Ok(prefix) = settings.get(PREFIX_KEY);
        let prefix = Prefix::from_setting(prefix.as_deref()).map_err(|e| vec![e])?;
        let parsed = Url::parse(url).map_err(|e| vec![format!("--url {url}: {e}")])?;
        if !prefix.ends(&parsed) {
            self.say(&format!(
                "warning: the overlay is mounted at {prefix}, but --url {url} doesn't end with that"
            ));
        }
        Ok(())
    }

    fn wait_for_propagation(&self) {
        self.say(&format!("waiting {} seconds for propagation", self.wait));
        std::thread::sleep(Duration::from_secs(self.wait));
    }

    fn state(&self, ignore: &[String]) -> Result<(Settings, State), Problems> {
        let settings = self.list().map_err(|e| vec![e])?;
        let state = State::load(&settings, ignore)?;
        Ok((settings, state))
    }

    /// Say what can be deleted now that `new` replaced the catalog in `state`, or
    /// if it was that already, the one before.
    fn say_leftovers(&self, settings: &Settings, state: &State, new: &Catalog) {
        let current = state.catalog.clone().filter(|c| c != new);
        let Some(old) = current.or_else(|| edit::previous(settings, state)) else {
            self.say("the previous catalog is gone, so see a backup for what was stored where");
            return;
        };
        for Leftover { place, used_by } in edit::leftovers(&old, new) {
            self.say(&if used_by.is_empty() {
                format!(
                    "next: delete this, unless something else than this overlay uses it: {place}"
                )
            } else {
                format!(
                    "KEEP this, which is still used by {}: {place}",
                    used_by.join(", ")
                )
            });
        }
    }

    /// Run a `config-store-entry` command. A value is passed on stdin, so it isn't
    /// on the command line, where its size is limited.
    fn entry(&self, command: &str, key: &[&str], value: Option<&str>) -> Result<String, String> {
        let mut c = Command::new("fastly");
        c.args(["config-store-entry", command, "--store-id", &self.store_id]);
        c.args(key);
        if value.is_some() {
            c.arg("--stdin");
        }
        c.stdin(if value.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        });
        c.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = c.spawn().map_err(|e| format!("cannot run fastly: {e}"))?;
        if let (Some(value), Some(mut stdin)) = (value, child.stdin.take()) {
            // If that fails, the command does too, and says why.
            let _ = stdin.write_all(value.as_bytes());
        }
        let out = child.wait_with_output().map_err(|e| e.to_string())?;
        if out.status.success() {
            return String::from_utf8(out.stdout).map_err(|e| e.to_string());
        }
        let text = String::from_utf8_lossy(&out.stderr) + String::from_utf8_lossy(&out.stdout);
        let line = text.lines().find(|l| l.contains("ERROR:"));
        Err(line.unwrap_or_else(|| text.trim()).to_string())
    }
}

/// Whether Fastly refused to create a key because it exists. A concurrent change is
/// a 409 too, but may be tried again.
fn is_duplicate(error: &str) -> bool {
    error.contains("409") && error.contains("Duplicate config store item key")
}

impl Environment for Fastly {
    fn list(&self) -> Result<Settings, String> {
        let mut tries = 1;
        loop {
            match self.entry("list", &["--json"], None) {
                Ok(json) => return Settings::from_json(&json),
                Err(e) if tries == TRIES => return Err(e),
                Err(_) => self.pause(),
            }
            tries += 1;
        }
    }

    fn create(&self, key: &str, value: &str) -> Result<bool, String> {
        match self.entry("create", &["--key", key], Some(value)) {
            Ok(_) => Ok(true),
            Err(e) if is_duplicate(&e) => Ok(false),
            Err(e) => Err(e),
        }
    }

    fn update(&self, key: &str, value: &str) -> Result<(), String> {
        self.entry("update", &["--key", key], Some(value)).map(drop)
    }

    fn delete(&self, key: &str) -> Result<(), String> {
        self.entry("delete", &["--key", key], None).map(drop)
    }

    fn verify(&self, artifacts: &Catalog) -> Result<(), Problems> {
        verify(artifacts, &self.stores).map(drop)
    }

    fn documents(&self, artifacts: &Catalog) -> Result<Vec<Document>, Problems> {
        documents(artifacts, &self.stores)
    }

    fn back_up(&self, settings: &Settings) -> Result<(), String> {
        let dir = self.backup.as_ref().ok_or("no backup directory")?;
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        let now = now.map_err(|e| e.to_string())?.as_millis();
        let file = dir.join(format!("{}-{now}.json", self.store_id));
        std::fs::File::create_new(&file)
            .and_then(|mut f| {
                f.write_all(settings.to_json().as_bytes())?;
                f.sync_all()
            })
            .map_err(|e| format!("{}: {e}", file.display()))?;
        self.say(&format!("backup: {}", file.display()));
        Ok(())
    }

    fn propagate(&self, artifacts: &Catalog, served: bool) -> Result<(), Problems> {
        self.wait_for_propagation();
        let Some(url) = &self.url else {
            return Ok(());
        };
        if !served {
            self.say("note: not checking the overlay, which doesn't use the catalog yet");
            return Ok(());
        }
        let mut problems = served_as(url, artifacts);
        if problems.is_empty() {
            self.say(&format!(
                "the overlay has {} archives as expected",
                artifacts.artifacts.len()
            ));
            return Ok(());
        }
        problems.push(
            "the catalog is current, but not served as expected; nothing after it was changed"
                .into(),
        );
        Err(problems)
    }

    fn propagate_undo(&self, artifacts: &Catalog, gone: &[&str]) -> Result<(), Problems> {
        self.wait_for_propagation();
        let Some(url) = &self.url else {
            self.say("note: not checking the overlay without --url");
            return Ok(());
        };
        let mut problems = served_as(url, artifacts);
        for path in gone {
            let url = origin_url(url, &format!("authors/id/{path}"), None);
            match curl(&url, true) {
                Ok(r) if r.status == 404 => {}
                Ok(r) => problems.push(format!("{url}: status {}, not 404", r.status)),
                Err(e) => problems.push(e),
            }
        }
        if problems.is_empty() {
            self.say("the overlay no longer uses the catalog");
            return Ok(());
        }
        problems.push(
            "the mode is legacy, but that is not seen yet, or something else is wrong; \
             run this again to check again"
                .into(),
        );
        Err(problems)
    }

    fn knows_catalog(&self, path: &str) -> Result<(), Problems> {
        let Some(url) = &self.url else {
            return Err(vec!["--url is needed, to check the overlay".into()]);
        };
        let url = origin_url(url, &format!("authors/id/{path}"), None);
        let headers = curl_head(&url).map_err(|e| vec![e])?.to_ascii_lowercase();
        let is_404 = headers.lines().next().is_some_and(|l| l.contains(" 404"));
        if is_404
            && headers
                .lines()
                .any(|l| l.trim() == "cache-control: no-store")
        {
            return Ok(());
        }
        Err(vec![format!(
            "{url} is not answered by a build that knows the catalog; deploy one first, or \
             correct --url, which has the path_prefix if there is one"
        )])
    }

    fn pause(&self) {
        std::thread::sleep(Duration::from_secs(2));
    }

    fn say(&self, message: &str) {
        eprintln!("{message}");
    }
}

/// The SHA-256 of a file in `CHECKSUMS`, as this overlay writes it. It is Perl code,
/// which isn't evaluated; anything unexpected is an error.
fn listed_sha256<'a>(list: &'a str, file: &str) -> Result<Option<&'a str>, String> {
    let start = format!("  '{file}' => {{");
    let mut lines = list.lines();
    if !lines.any(|l| l == start) {
        return Ok(None);
    }
    let mut found = Vec::new();
    let mut ended = false;
    for l in lines.by_ref() {
        if l == "  }" || l == "  }," {
            ended = true;
            break;
        }
        if let Some(value) = l.strip_prefix("    'sha256' => '") {
            found.push(value.trim_end_matches(',').trim_end_matches('\''));
        }
    }
    if lines.any(|l| l == start) {
        return Err(format!("{file} is there more than once"));
    }
    match found[..] {
        [sha256] if ended => Ok(Some(sha256)),
        _ => Err(format!("the entry of {file} is not as expected")),
    }
}

/// Check that the overlay serves these artifacts with the right bytes, or if they
/// are withdrawn doesn't, and that `.sha256` and `CHECKSUMS` agree.
fn served_as(url: &str, artifacts: &Catalog) -> Problems {
    let mut problems = Vec::new();
    let mut lists: BTreeMap<String, Result<String, String>> = BTreeMap::new();
    for a in &artifacts.artifacts {
        let url = origin_url(url, &format!("authors/id/{}", a.path), None);
        let get = |url: &str| curl(url, true);
        let mut problem = |e: String| problems.push(format!("{url}: {e}"));
        let (dir, _) = url.rsplit_once('/').unwrap_or_default();
        let (_, file) = a.path.rsplit_once('/').unwrap_or_default();
        let list = lists.entry(dir.to_string()).or_insert_with(|| {
            let r = get(&format!("{dir}/CHECKSUMS"))?;
            match r.status {
                200 => Ok(String::from_utf8_lossy(&r.response).into_owned()),
                status => Err(format!("CHECKSUMS: status {status}")),
            }
        });
        match list {
            Ok(list) => match (listed_sha256(list, file), &a.withdrawn) {
                (Err(e), _) => problem(format!("CHECKSUMS: {e}")),
                (Ok(None), None) => problem("it is not in CHECKSUMS".into()),
                (Ok(Some(_)), Some(_)) => problem("CHECKSUMS still has it".into()),
                (Ok(Some(sha256)), None) if sha256 != a.sha256 => {
                    problem(format!("CHECKSUMS has another SHA-256, {sha256}"));
                }
                _ => {}
            },
            Err(e) => problem(e.clone()),
        }
        let sha256 = get(&format!("{url}.sha256"));
        if a.withdrawn.is_some() {
            for (what, reply) in [("", get(&url)), (".sha256: ", sha256)] {
                match reply {
                    Ok(r) if r.status == 410 => {}
                    Ok(r) => problem(format!("{what}status {}, not 410", r.status)),
                    Err(e) => problem(e),
                }
            }
            continue;
        }
        match get(&url) {
            Ok(r) if r.status == 200 => {
                for e in publish::check_archive(a, &r.response)
                    .err()
                    .unwrap_or_default()
                {
                    problem(e);
                }
            }
            Ok(r) => problem(format!("status {}", r.status)),
            Err(e) => problem(e),
        }
        match sha256 {
            Ok(r)
                if r.status == 200
                    && r.response == format!("{}  {file}\n", a.sha256).as_bytes() => {}
            Ok(r) => problem(format!(".sha256 is not as expected, status {}", r.status)),
            Err(e) => problem(e),
        }
    }
    problems
}

/// Fetch everything that isn't withdrawn, and compare digests.
fn verify(catalog: &Catalog, stores: &BTreeMap<String, PathBuf>) -> Result<String, Problems> {
    let checked = each_available(catalog, |a, backend, object| {
        let mut found = fetch(backend, object, stores)
            .map_err(|e| vec![e])
            .and_then(|bytes| publish::check_archive(a, &bytes))
            .err()
            .unwrap_or_default();
        found.extend(fetch_document(a, backend, stores).err().unwrap_or_default());
        if found.is_empty() { Ok(()) } else { Err(found) }
    })?;
    Ok(format!("ok: {} artifacts\n", checked.len()))
}

/// The metadata documents of everything that isn't withdrawn.
fn documents(
    catalog: &Catalog,
    stores: &BTreeMap<String, PathBuf>,
) -> Result<Vec<Document>, Problems> {
    let all = each_available(catalog, |a, backend, _| fetch_document(a, backend, stores))?;
    Ok(all.into_iter().flatten().collect())
}

/// Do something with every artifact that isn't withdrawn, its backend and its object,
/// several at once.
fn each_available<T: Send>(
    catalog: &Catalog,
    work: impl Fn(&Artifact, &Backend, &str) -> Result<T, Problems> + Sync,
) -> Result<Vec<T>, Problems> {
    let available: Vec<(&Artifact, &str, &str)> = catalog
        .artifacts
        .iter()
        .filter_map(|a| match a.availability()? {
            Availability::Available { backend, object } => Some((a, backend, object)),
            Availability::Withdrawn(_) => None,
        })
        .collect();
    let next = AtomicUsize::new(0);
    let results = Mutex::new((Vec::new(), Vec::new()));
    std::thread::scope(|s| {
        for _ in 0..FETCHES {
            s.spawn(|| {
                while let Some((a, backend, object)) =
                    available.get(next.fetch_add(1, Ordering::Relaxed))
                {
                    let result = work(a, &catalog.backends[*backend], object);
                    let mut results = results.lock().unwrap();
                    match result {
                        Ok(done) => results.0.push(done),
                        Err(found) => {
                            let found = found.into_iter().map(|e| format!("{}: {e}", a.path));
                            results.1.extend(found);
                        }
                    }
                }
            });
        }
    });
    let (done, mut problems) = results.into_inner().unwrap();
    if problems.is_empty() {
        return Ok(done);
    }
    problems.sort();
    Err(problems)
}

/// The metadata document of an artifact, if it has one.
fn fetch_document(
    a: &Artifact,
    backend: &Backend,
    stores: &BTreeMap<String, PathBuf>,
) -> Result<Option<Document>, Problems> {
    let Some(m) = &a.metadata else {
        return Ok(None);
    };
    // Unlike clients, which are sent to the archives, the overlay reads this itself.
    let mut backend = backend.clone();
    if let Backend::Http { delivery, .. } = &mut backend {
        *delivery = Delivery::Proxy;
    }
    fetch(&backend, &m.object, stores)
        .map_err(|e| vec![format!("metadata: {e}")])
        .and_then(|bytes| check_document(a, &m.sha256, &bytes))
        .map(Some)
}

/// Check the bytes of a metadata document, and that it is about this archive.
fn check_document(a: &Artifact, want: &str, bytes: &[u8]) -> Result<Document, Problems> {
    let sha256 = sha256_hex(bytes);
    if sha256 != want {
        return Err(vec![format!("metadata has SHA-256 {sha256}, not {want}")]);
    }
    let text = std::str::from_utf8(bytes).map_err(|e| vec![format!("metadata: {e}")])?;
    let wrong = |p: Problems| p.into_iter().map(|e| format!("metadata: {e}")).collect();
    Document::from_json(text, a).map_err(wrong)
}

/// Get an object the way the overlay or its clients would.
fn fetch(
    backend: &Backend,
    object: &str,
    stores: &BTreeMap<String, PathBuf>,
) -> Result<Vec<u8>, String> {
    let (base_url, delivery, redirects) = match backend {
        Backend::Http {
            base_url,
            delivery,
            redirects,
        } => (base_url, delivery, redirects),
        Backend::Kv { store } => {
            let dir: &Path = stores
                .get(store)
                .ok_or_else(|| format!("not checked: use --kv {store}=DIR"))?;
            let file = dir.join(object);
            return std::fs::read(&file).map_err(|e| format!("{}: {e}", file.display()));
        }
    };
    let url = origin_url(base_url, object, None);
    let (status, body) = match delivery {
        // The client follows whatever it gets.
        Delivery::Redirect => {
            let reply = curl(&url, true)?;
            (reply.status, reply.response)
        }
        Delivery::Proxy => {
            let parse = |url: &str| Url::parse(url).map_err(|e| format!("{url}: {e}"));
            let send = |hop: &Hop| curl(hop.url.as_str(), false);
            let done = redirect::follow(&parse(base_url)?, redirects.as_ref(), parse(&url)?, send)
                .map_err(|e| e.to_string())?;
            (done.status, done.response)
        }
    };
    if status != 200 {
        return Err(format!("{url}: status {status}"));
    }
    Ok(body)
}

/// One GET, repeated if it fails in a way that may be temporary.
fn curl(url: &str, follow: bool) -> Result<Reply<Vec<u8>>, String> {
    let mut tries = 1;
    loop {
        let reply = curl_once(url, follow);
        let temporary = match &reply {
            Ok(r) => r.status == 429 || r.status >= 500,
            Err(_) => true,
        };
        if !temporary || tries == TRIES {
            return reply;
        }
        std::thread::sleep(Duration::from_secs(tries));
        tries += 1;
    }
}

/// A `curl` command with the options for any request.
fn curl_command() -> Command {
    let mut command = Command::new("curl");
    // `-q` first, to ignore the user's settings.
    command.args(["-q", "--silent", "--show-error", "--globoff"]);
    command.args(["--proto", "=http,https", "--max-filesize", MAX_BYTES]);
    command.args(["--connect-timeout", "20", "--max-time", "300"]);
    command
}

fn curl_output(mut command: Command, url: &str) -> Result<(Vec<u8>, String), String> {
    let out = command
        .args(["--url", url])
        .output()
        .map_err(|e| format!("cannot run curl: {e}"))?;
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    if !out.status.success() {
        return Err(format!(
            "{url}: {}",
            stderr.lines().next().unwrap_or("curl failed")
        ));
    }
    Ok((out.stdout, stderr))
}

/// The status line and headers of a HEAD request.
fn curl_head(url: &str) -> Result<String, String> {
    let mut command = curl_command();
    command.arg("--head");
    let (headers, _) = curl_output(command, url)?;
    Ok(String::from_utf8_lossy(&headers).into_owned())
}

fn curl_once(url: &str, follow: bool) -> Result<Reply<Vec<u8>>, String> {
    let mut command = curl_command();
    if follow {
        command.args(["--location", "--max-redirs", "10"]);
    }
    // The body goes to stdout, and this to stderr.
    command.args(["--write-out", "%{stderr}%{http_code} %{redirect_url}"]);
    let (response, stderr) = curl_output(command, url)?;
    let (status, location) = stderr
        .lines()
        .last()
        .and_then(|line| line.split_once(' '))
        .ok_or("unexpected output from curl")?;
    Ok(Reply {
        status: status.parse().map_err(|_| "unexpected status from curl")?,
        location: Some(location.to_string()).filter(|l| !l.is_empty()),
        response,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    const DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures");
    const ARCHIVE: &[u8] = include_bytes!("../tests/fixtures/checksums/Personal-Tools-0.01.tar.gz");

    /// Status, header lines and body.
    type Answer = (u16, &'static str, Vec<u8>);

    /// Serve the archive at `/files/good`, and other things that a server may
    /// do elsewhere. Returns the URL.
    fn serve() -> String {
        let mut busy = 0;
        serve_with(move |path| match path {
            "/files/good" => (200, "", ARCHIVE.into()),
            "/files/other" => (200, "", b"other".into()),
            "/files/document" => (200, "", document("0.0").into()),
            "/files/document-of-another" => (200, "", document("0.7").into()),
            "/files/moved" => (302, "Location: /files/good\r\n", Vec::new()),
            "/files/busy" if busy > 0 => (200, "", ARCHIVE.into()),
            "/files/busy" => {
                busy += 1;
                (503, "", Vec::new())
            }
            _ => (404, "", b"no".into()),
        })
    }

    /// Metadata of what `catalog` calls Personal-Tools.
    fn document(version: &str) -> String {
        json!({
            "metadata_version": 1, "name": "Personal-Tools", "version": version,
            "path": format!("L/LO/LOCAL/Personal-Tools-{version}.tar.gz"),
            "sha256": sha256_hex(ARCHIVE), "kind": "personal",
            "provides": {"Personal::Tools": version},
            "prerequisites": {"status": "unknown"},
        })
        .to_string()
    }

    fn serve_with(mut answer: impl FnMut(&str) -> Answer + Send + 'static) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request = String::new();
                reader.read_line(&mut request).unwrap();
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap() > 2 {
                    line.clear();
                }
                let (status, headers, body) = answer(request.split(' ').nth(1).unwrap());
                let head = format!(
                    "HTTP/1.1 {status} X\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                stream.write_all(head.as_bytes()).unwrap();
                if !request.starts_with("HEAD") {
                    stream.write_all(&body).unwrap();
                }
            }
        });
        url
    }

    #[test]
    fn checks_what_an_overlay_serves() {
        // Artifact 0 is available, and 1 is withdrawn.
        let c = catalog(json!({"type": "kv", "store": "x"}), &["x"]);
        const FILE: &str = "/authors/id/L/LO/LOCAL/Personal-Tools-0.";
        // What is wrong with an overlay, and what should be said about it.
        for (wrong, want) in [
            ("", ""),
            ("gone", "0.0.tar.gz: status 404"),
            ("bytes", "0.0.tar.gz: the 5 bytes have"),
            ("digest", "0.0.tar.gz: .sha256 is not as expected"),
            ("withdrawn", "0.1.tar.gz: status 200, not 410"),
            ("sidecar name", "0.0.tar.gz: .sha256 is not as expected"),
            ("list", "0.1.tar.gz: CHECKSUMS still has it"),
            ("not listed", "0.0.tar.gz: it is not in CHECKSUMS"),
            (
                "other listed",
                "0.0.tar.gz: CHECKSUMS has another SHA-256, 000",
            ),
            ("twice", "0.0.tar.gz is there more than once"),
            (
                "no digest",
                "the entry of Personal-Tools-0.0.tar.gz is not as",
            ),
            ("no list", "0.0.tar.gz: CHECKSUMS: status 404"),
        ] {
            let url = serve_with(move |path| {
                let file = match wrong {
                    "sidecar name" => "x",
                    _ => "Personal-Tools-0.0.tar.gz",
                };
                let line = format!("{}  {file}\n", sha256_hex(ARCHIVE)).into_bytes();
                let (file, ok, not) = (path.strip_prefix(FILE), 200, (404, "", Vec::new()));
                match (file, wrong) {
                    (Some("0.tar.gz"), "gone") => not,
                    (Some("0.tar.gz"), "bytes") => (ok, "", b"other".into()),
                    (Some("0.tar.gz"), _) => (ok, "", ARCHIVE.into()),
                    (Some("0.tar.gz.sha256"), "digest") => (ok, "", b"0".into()),
                    (Some("0.tar.gz.sha256"), _) => (ok, "", line),
                    (Some("1.tar.gz"), "withdrawn") => (ok, "", ARCHIVE.into()),
                    (Some("1.tar.gz" | "1.tar.gz.sha256"), _) => (410, "", Vec::new()),
                    (None, "no list") => not,
                    (None, _) if path.ends_with("/LOCAL/CHECKSUMS") => {
                        let entry = |version: &str, sha256: &str| {
                            format!(
                                "  'Personal-Tools-{version}.tar.gz' => {{\n    \
                                 'md5' => '1',\n    'sha256' => '{sha256}',\n    \
                                 'sha256-ungz' => '2',\n    'size' => 3\n  }},\n"
                            )
                        };
                        let right = entry("0.0", &sha256_hex(ARCHIVE));
                        // One whose name ends in the same is another file.
                        let other = right.replace("'Personal", "'Not-Personal");
                        let list = other
                            + &match wrong {
                                "list" => right + &entry("0.1", "0"),
                                "not listed" => String::new(),
                                "other listed" => entry("0.0", &"0".repeat(64)),
                                "twice" => right.repeat(2),
                                "no digest" => right.replace("'sha256'", "'sha1'"),
                                _ => right,
                            };
                        (ok, "", list.into_bytes())
                    }
                    _ => not,
                }
            });
            let problems = served_as(&url, &c);
            if want.is_empty() {
                assert_eq!(problems, [""; 0]);
            } else {
                let found = problems.iter().any(|p| p.contains(want));
                assert!(found, "missing {want:?} in {problems:?}");
            }
        }
    }

    fn overlay(url: Option<String>) -> Fastly {
        Fastly {
            store_id: "x".into(),
            stores: BTreeMap::new(),
            backup: None,
            url,
            wait: 0,
        }
    }

    #[test]
    fn notices_that_an_undo_is_not_seen_yet() {
        let mut none = catalog(json!({"type": "kv", "store": "x"}), &["x"]);
        none.artifacts.clear();
        let gone = ["L/LO/LOCAL/Foo-1.0.tar.gz"];
        for (status, want) in [(404, None), (200, Some("status 200, not 404"))] {
            let url = serve_with(move |_| (status, "", Vec::new()));
            let result = overlay(Some(url)).propagate_undo(&none, &gone);
            match want {
                None => result.unwrap(),
                Some(want) => {
                    let err = result.unwrap_err();
                    assert!(err[0].contains(want), "{err:?}");
                    assert!(err[1].contains("run this again"), "{err:?}");
                }
            }
        }
    }

    #[test]
    fn notices_an_old_build() {
        let new = serve_with(|_| (404, "Cache-Control: no-store\r\n", Vec::new()));
        overlay(Some(new)).knows_catalog("x").unwrap();
        for answer in [(404, ""), (200, "Cache-Control: no-store\r\n")] {
            let old = serve_with(move |_| (answer.0, answer.1, Vec::new()));
            let err = overlay(Some(old)).knows_catalog("x").unwrap_err();
            assert!(err[0].contains("deploy one first"), "{err:?}");
        }
        let err = overlay(None).knows_catalog("x").unwrap_err();
        assert!(err[0].contains("--url is needed"), "{err:?}");
    }

    /// A catalog with one artifact for each object, and a withdrawn one.
    fn catalog(backend: Value, objects: &[&str]) -> Catalog {
        let artifact = |i: usize| {
            json!({
                "name": "Personal-Tools", "version": format!("0.{i}"),
                "path": format!("L/LO/LOCAL/Personal-Tools-0.{i}.tar.gz"),
                "sha256": sha256_hex(ARCHIVE),
            })
        };
        let mut artifacts: Vec<Value> = Vec::new();
        for (i, object) in objects.iter().enumerate() {
            let mut a = artifact(i);
            a["backend"] = "files".into();
            a["object"] = (*object).into();
            artifacts.push(a);
        }
        let mut withdrawn = artifact(objects.len());
        withdrawn["withdrawn"] = json!({"date": "2026-12-29", "category": "other"});
        artifacts.push(withdrawn);
        let v = json!({
            "catalog_version": 1, "namespace": "LOCAL",
            "backends": {"files": backend}, "artifacts": artifacts,
        });
        Catalog::from_json(&v.to_string()).unwrap()
    }

    #[test]
    fn verifies_http_backends() {
        let base_url = format!("{}/files", serve());
        let check = |options: Value, objects: &[&str]| {
            let mut backend = json!({"type": "http", "base_url": base_url});
            backend
                .as_object_mut()
                .unwrap()
                .extend(options.as_object().unwrap().clone());
            verify(&catalog(backend, objects), &BTreeMap::new())
        };
        // A temporary failure is not reported.
        assert_eq!(
            check(json!({}), &["good", "busy"]).unwrap(),
            "ok: 2 artifacts\n"
        );

        let err = check(json!({}), &["good", "other", "gone", "moved"]).unwrap_err();
        assert_eq!(err.len(), 3, "{err:?}");
        assert!(err[0].contains("0.1.tar.gz: the 5 bytes have"), "{err:?}");
        assert!(err[1].contains("/files/gone: status 404"), "{err:?}");
        // The overlay wouldn't follow that either, unless it may.
        assert!(err[2].contains("redirects are not enabled"), "{err:?}");
        check(json!({"redirects": {}}), &["moved"]).unwrap();
        check(json!({"delivery": "redirect"}), &["moved"]).unwrap();
    }

    #[test]
    fn verifies_metadata() {
        let backend = json!({"type": "http", "base_url": format!("{}/files", serve())});
        let mut c = catalog(backend, &["good"]);
        let mut verify_with = |object: &str, bytes: &[u8]| {
            let m = json!({"object": object, "sha256": sha256_hex(bytes)});
            c.artifacts[0].metadata = serde_json::from_value(m).unwrap();
            verify(&c, &BTreeMap::new())
        };
        let right = document("0.0");
        verify_with("document", right.as_bytes()).unwrap();
        let m = json!({"object": "document", "sha256": sha256_hex(right.as_bytes())});
        let mut one = catalog(
            json!({"type": "http", "base_url": format!("{}/files", serve())}),
            &["good", "good"],
        );
        one.artifacts[0].metadata = serde_json::from_value(m).unwrap();
        let found = documents(&one, &BTreeMap::new()).unwrap();
        assert_eq!(found.len(), 1);
        assert!(found[0].provides.contains_key("Personal::Tools"));
        for (object, bytes, want) in [
            ("good", right.as_bytes(), "metadata has SHA-256"),
            ("gone", right.as_bytes(), "metadata: http"),
            // The digest is right, but not what has it.
            ("other", b"other", "metadata: expected value"),
            (
                "document-of-another",
                document("0.7").as_bytes(),
                "metadata: version is 0.7, but 0.0",
            ),
        ] {
            let err = verify_with(object, bytes).unwrap_err();
            assert!(err.join("\n").contains(want), "{object}: {err:?}");
        }
    }

    #[test]
    fn documents_are_read_as_the_overlay_does() {
        let base_url = serve_with(|path| match path {
            "/archive" => (302, "Location: /moved/archive\r\n", Vec::new()),
            "/moved/archive" => (200, "", ARCHIVE.into()),
            "/document" => (302, "Location: /moved/document\r\n", Vec::new()),
            "/moved/document" => (200, "", document("0.0").into()),
            _ => (404, "", Vec::new()),
        });
        let check = |options: Value, with_document: bool| {
            let mut backend = json!({"type": "http", "base_url": base_url});
            let options = options.as_object().unwrap().clone();
            backend.as_object_mut().unwrap().extend(options);
            let mut c = catalog(backend, &["archive"]);
            let m = json!({"object": "document", "sha256": sha256_hex(document("0.0").as_bytes())});
            if with_document {
                c.artifacts[0].metadata = serde_json::from_value(m).unwrap();
                let read = documents(&c, &BTreeMap::new());
                assert_eq!(read.is_ok(), verify(&c, &BTreeMap::new()).is_ok());
            }
            verify(&c, &BTreeMap::new())
        };
        // Clients follow redirects to the archive, whatever the policy is.
        let redirect = json!({"delivery": "redirect"});
        check(redirect.clone(), false).unwrap();
        let err = check(redirect, true).unwrap_err();
        assert_eq!(err.len(), 1, "{err:?}");
        assert!(err[0].contains("metadata: ") && err[0].contains("redirects are not enabled"));
        check(json!({"delivery": "redirect", "redirects": {}}), true).unwrap();
        check(json!({"redirects": {}}), true).unwrap();
    }

    #[test]
    fn documents_can_be_too_long() {
        let max = cpan_overlay_core::release::MAX_DOCUMENT_LEN;
        let c = catalog(json!({"type": "kv", "store": "x"}), &["x"]);
        for (len, ok) in [(max, true), (max + 1, false)] {
            let text = document("0.0");
            let text = text.clone() + &" ".repeat(len - text.len());
            let sha256 = sha256_hex(text.as_bytes());
            let checked = check_document(&c.artifacts[0], &sha256, text.as_bytes());
            assert_eq!(checked.is_ok(), ok, "{checked:?}");
        }
    }

    #[test]
    fn verifies_kv_stores_from_files() {
        let backend = json!({"type": "kv", "store": "dists"});
        let c = catalog(backend, &["Personal-Tools-0.01.tar.gz"]);
        let err = verify(&c, &BTreeMap::new()).unwrap_err();
        assert!(
            err[0].contains("not checked: use --kv dists=DIR"),
            "{err:?}"
        );
        let dir = Path::new(DIR).join("checksums");
        verify(&c, &BTreeMap::from([("dists".into(), dir)])).unwrap();
    }

    #[test]
    fn only_a_duplicate_key_is_one() {
        // As Fastly says it.
        assert!(is_duplicate(
            "ERROR: the Fastly API returned 409 Conflict: Duplicate config store item key: a."
        ));
        assert!(!is_duplicate(
            "ERROR: the Fastly API returned 409 Conflict: Conflict (Failed to update resources \
             for dictionary x due to concurrent requests.)."
        ));
    }

    #[test]
    fn unusable_arguments() {
        for args in [
            "",
            "publish",
            "verify",
            "verify a b",
            "verify --ignore x a",
            "verify --kv x a",
            "backfill --kv",
            "check --manifest a --activate b",
            // Before anything is run.
            "publish x",
            "publish --yes --activate a x",
            "publish --generation a x",
            "publish --wait soon --activate a x",
            "discard --yes x",
            "index --yes x",
            "index --url a x",
            "index --metadata /nowhere x",
            "migrate --undo --catalog a x",
            "init --generation a x",
            "init --manifest a --generation b --url c x",
            "withdraw --path a --category silly --date 2026-12-30 x",
            "withdraw --path a --category legal x",
            "move --to a x",
            "move --from a --path b --to c x",
        ] {
            let args: Vec<String> = args.split_whitespace().map(String::from).collect();
            run(&args).unwrap_err();
        }
    }
}
