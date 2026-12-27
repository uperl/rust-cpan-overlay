//! `CHECKSUMS` for the overlay author directory, laid out exactly as
//! CPAN::Checksums does (Data::Dumper, read by clients through `Safe`).
//!
//! It is a pure function of the manifest, so it cannot list an archive the
//! overlay does not serve. Every configured artifact is listed, active or
//! not, because artifact paths stay downloadable after an override is
//! deactivated. The file is not signed; upstream signatures are never copied.

use crate::manifest::Manifest;

pub fn render(manifest: &Manifest) -> String {
    let cpan_path = quote(&manifest.namespace_dir());
    let mut dists: Vec<_> = manifest.releases().collect();
    dists.sort_by(|a, b| a.file_name().cmp(b.file_name()));

    let mut out = format!(
        "# CHECKSUMS file written by CPAN Overlay (v{})\n# This file is not signed.\n",
        crate::VERSION
    );
    if dists.is_empty() {
        out.push_str("$cksum = {};\n");
        return out;
    }
    let entries: Vec<String> = dists
        .iter()
        .map(|d| {
            // Sorted by key, like Data::Dumper with Sortkeys.
            let fields: Vec<String> = [
                ("cpan_path", Some(cpan_path.clone())),
                ("md5", d.md5.as_deref().map(quote)),
                ("md5-ungz", d.md5_ungz.as_deref().map(quote)),
                ("mtime", d.mtime.as_deref().map(quote)),
                ("sha256", Some(quote(&d.sha256))),
                ("sha256-ungz", d.sha256_ungz.as_deref().map(quote)),
                ("size", d.size.map(|n| n.to_string())),
            ]
            .into_iter()
            .filter_map(|(k, v)| Some(format!("    '{k}' => {}", v?)))
            .collect();
            format!(
                "  {} => {{\n{}\n  }}",
                quote(d.file_name()),
                fields.join(",\n")
            )
        })
        .collect();
    out.push_str(&format!("$cksum = {{\n{}\n}};\n", entries.join(",\n")));
    out
}

/// A single-quoted Perl string.
fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive;
    use serde_json::{Value, json};

    /// Written by CPAN::Checksums 2.14 for the two archives next to it.
    const GOLDEN: &str = include_str!("../tests/fixtures/checksums/CHECKSUMS");
    const ARCHIVES: [(&str, &[u8]); 2] = [
        (
            "Foo-Bar-1.2401.zip",
            include_bytes!("../tests/fixtures/checksums/Foo-Bar-1.2401.zip"),
        ),
        (
            "Personal-Tools-0.01.tar.gz",
            include_bytes!("../tests/fixtures/checksums/Personal-Tools-0.01.tar.gz"),
        ),
    ];

    /// The sample manifest, pointed at the given archives' names and bytes.
    fn manifest(archives: &[(&str, &[u8])]) -> Value {
        let mut v: Value =
            serde_json::from_str(include_str!("../tests/fixtures/manifest.json")).unwrap();
        for (d, (file, bytes)) in v["distributions"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .zip(archives)
        {
            let info = archive::inspect(file, bytes).unwrap();
            d["path"] = format!("L/LO/LOCAL/{file}").into();
            d["mtime"] = "2026-11-26".into();
            d["size"] = info.size.into();
            d["md5"] = info.digests.md5.into();
            d["sha256"] = info.digests.sha256.into();
            if let Some(ungz) = info.ungz {
                d["md5_ungz"] = ungz.md5.into();
                d["sha256_ungz"] = ungz.sha256.into();
            }
        }
        v
    }

    fn body(v: &Value) -> String {
        let text = render(&Manifest::from_json(&v.to_string()).unwrap());
        without_comments(&text)
    }

    fn without_comments(s: &str) -> String {
        s.lines()
            .filter(|l| !l.starts_with('#'))
            .map(|l| format!("{l}\n"))
            .collect()
    }

    #[test]
    fn matches_cpan_checksums() {
        assert_eq!(body(&manifest(&ARCHIVES)), without_comments(GOLDEN));
    }

    #[test]
    fn follows_replacement_and_removal() {
        let mut v = manifest(&ARCHIVES);
        let old_sha = v["distributions"][1]["sha256"]
            .as_str()
            .unwrap()
            .to_string();

        let (_, bytes) = ARCHIVES[1];
        v = manifest(&[ARCHIVES[0], ("Personal-Tools-0.02.zip", &bytes[1..])]);
        let text = body(&v);
        assert!(text.contains("'Personal-Tools-0.02.zip' => {"));
        assert!(!text.contains("Personal-Tools-0.01") && !text.contains(&old_sha));

        v["distributions"].as_array_mut().unwrap().remove(1);
        let text = body(&v);
        assert!(text.contains("Foo-Bar") && !text.contains("Personal-Tools"));

        // Suppressing a distribution publishes no archive.
        v["distributions"] = json!([{"name": "X", "kind": "suppressed", "rationale": "r"}]);
        assert_eq!(body(&v), "$cksum = {};\n");
        v["distributions"] = json!([]);
        assert_eq!(body(&v), "$cksum = {};\n");
    }

    #[test]
    fn omits_unknown_optional_fields() {
        let m = Manifest::from_json(include_str!("../tests/fixtures/manifest.json")).unwrap();
        let text = render(&m);
        assert!(text.contains(
            "  'Foo-Bar-1.24.1.tar.gz' => {\n    'cpan_path' => 'L/LO/LOCAL',\n    'sha256' => '2c26"
        ));
        assert!(text.contains("    'size' => 1234\n  },\n"));
    }

    #[test]
    fn quotes_perl_strings() {
        assert_eq!(quote(r"a'b\c$d"), r"'a\'b\\c$d'");
    }
}
