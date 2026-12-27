//! Fill in the archive metadata of a manifest from the archives themselves.
//!
//!     cargo run -p cpan-overlay-core --example archive-metadata -- \
//!         manifest.json archive-dir > new-manifest.json
//!
//! Each personal or patched distribution whose archive is in `archive-dir`
//! (under the file name in its `path`) gets `size`, `md5`, `sha256`, and for
//! gzip archives `md5_ungz` and `sha256_ungz`, replacing any old values.
//! `mtime` is kept as written, because a file's own modification time is
//! often just when it was downloaded. Other distributions are left alone and
//! reported on stderr.

use std::path::Path;

use cpan_overlay_core::{Manifest, archive};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [manifest, dir] = args.as_slice() else {
        return Err("usage: archive-metadata <manifest.json> <archive-dir>".into());
    };
    let mut v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(manifest)?)?;
    for d in v["distributions"].as_array_mut().into_iter().flatten() {
        let Some(path) = d["path"].as_str() else {
            continue; // suppressed
        };
        let file = path.rsplit('/').next().unwrap_or(path).to_string();
        let bytes = match std::fs::read(Path::new(dir).join(&file)) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                eprintln!("{file}: not in {dir}, left unchanged");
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
    let json = serde_json::to_string_pretty(&v)?;
    Manifest::from_json(&json)?;
    println!("{json}");
    Ok(())
}
