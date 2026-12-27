//! Fill in the archive metadata of a manifest from the archives themselves.
//!
//!     cargo run -p cpan-overlay-core --example archive-metadata -- \
//!         [--allow-missing] manifest.json archive-dir > new-manifest.json
//!
//! Each personal or patched distribution gets `size`, `md5`, `sha256`, and for
//! gzip archives `md5_ungz` and `sha256_ungz`, from the archive in `archive-dir`
//! with the file name in its `path`. These replace any old values. `mtime` is
//! kept as written, because a file's own modification time is often just when it
//! was downloaded.
//!
//! It is an error if any of those archives is missing, since the manifest would
//! then keep metadata that was not checked. `--allow-missing` updates only the
//! distributions whose archives are there, and reports the others on stderr.

use std::error::Error;
use std::io::ErrorKind;
use std::path::Path;

use cpan_overlay_core::{Manifest, archive};
use serde_json::Value;

const USAGE: &str = "usage: archive-metadata [--allow-missing] <manifest.json> <archive-dir>";

fn main() -> Result<(), Box<dyn Error>> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let count = args.len();
    args.retain(|arg| arg != "--allow-missing");
    let allow_missing = args.len() < count;
    let [manifest, dir] = args.as_slice() else {
        return Err(USAGE.into());
    };
    if manifest.starts_with('-') {
        return Err(USAGE.into());
    }
    let mut v: Value = serde_json::from_str(&std::fs::read_to_string(manifest)?)?;
    for file in fill(&mut v, Path::new(dir), allow_missing)? {
        eprintln!("{file}: not in {dir}, left unchanged");
    }
    let json = serde_json::to_string_pretty(&v)?;
    Manifest::from_json(&json)?;
    println!("{json}");
    Ok(())
}

/// Update the distributions of `manifest` from the archives in `dir`. Returns the
/// file names of missing archives, which are an error unless `allow_missing`.
fn fill(
    manifest: &mut Value,
    dir: &Path,
    allow_missing: bool,
) -> Result<Vec<String>, Box<dyn Error>> {
    let mut missing = Vec::new();
    for d in manifest["distributions"]
        .as_array_mut()
        .into_iter()
        .flatten()
    {
        if d["kind"] == "suppressed" {
            continue; // It has no archive.
        }
        let path = d["path"]
            .as_str()
            .ok_or_else(|| format!("distribution {}: no path", d["name"]))?;
        let file = path.rsplit('/').next().unwrap_or(path).to_string();
        let bytes = match std::fs::read(dir.join(&file)) {
            Ok(b) => b,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                missing.push(file);
                continue;
            }
            Err(e) => return Err(format!("{file}: {e}").into()),
        };
        let info = archive::inspect(&file, &bytes).map_err(|e| format!("{file}: {e}"))?;
        let d = d.as_object_mut().ok_or("distribution is not an object")?;
        d.insert("size".into(), info.size.into());
        d.insert("md5".into(), info.digests.md5.into());
        d.insert("sha256".into(), info.digests.sha256.into());
        d.remove("md5_ungz");
        d.remove("sha256_ungz");
        if let Some(ungz) = info.ungz {
            d.insert("md5_ungz".into(), ungz.md5.into());
            d.insert("sha256_ungz".into(), ungz.sha256.into());
        }
    }
    if !missing.is_empty() && !allow_missing {
        return Err(format!(
            "not in {}: {} (--allow-missing leaves these unchanged)",
            dir.display(),
            missing.join(", ")
        )
        .into());
    }
    Ok(missing)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The sample manifest, of which only Personal-Tools has an archive in `dir()`,
    /// and a suppressed distribution.
    fn sample() -> Value {
        let mut v: Value =
            serde_json::from_str(include_str!("../tests/fixtures/manifest.json")).unwrap();
        let suppressed = json!({"name": "X", "kind": "suppressed", "rationale": "r"});
        v["distributions"].as_array_mut().unwrap().push(suppressed);
        v
    }

    fn dir() -> &'static Path {
        Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/checksums"
        ))
    }

    #[test]
    fn a_missing_archive_is_an_error() {
        let err = fill(&mut sample(), dir(), false).unwrap_err().to_string();
        assert!(err.contains("Foo-Bar-1.24.1.tar.gz"), "{err}");
        assert!(!err.contains("Personal-Tools"), "{err}");
    }

    #[test]
    fn allow_missing_updates_what_is_there() {
        let mut v = sample();
        let missing = fill(&mut v, dir(), true).unwrap();
        assert_eq!(missing, ["Foo-Bar-1.24.1.tar.gz"]);
        assert_eq!(v["distributions"][0], sample()["distributions"][0]);
        assert_eq!(v["distributions"][1]["size"], 856);
        assert_eq!(v["distributions"][2], sample()["distributions"][2]);
        Manifest::from_json(&v.to_string()).unwrap();
    }

    #[test]
    fn suppressed_distributions_have_no_archive_to_miss() {
        let mut v = sample();
        v["distributions"].as_array_mut().unwrap().remove(0);
        assert!(fill(&mut v, dir(), false).unwrap().is_empty());
        assert_eq!(v["distributions"][0]["size"], 856);
    }
}
