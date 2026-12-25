//! Minimal homepage. The full website and API are milestone 3; this page
//! only has to make clear that this is an overlay and how to use it.

use crate::manifest::{Entry, Manifest};

const REPO_URL: &str = "https://github.com/uperl/rust-cpan-overlay";

pub fn render(manifest: &Manifest) -> String {
    let title = manifest.site.title.as_deref().unwrap_or("CPAN Overlay");
    let url = manifest
        .site
        .public_url
        .as_deref()
        .map(|u| u.trim_end_matches('/').to_string())
        .unwrap_or_else(|| "https://this-overlay.example".to_string());

    let mut html = String::new();
    html.push_str("<!doctype html>\n<html lang=\"en\"><head><meta charset=\"utf-8\">");
    html.push_str("<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">");
    html.push_str(&format!("<title>{}</title>", esc(title)));
    html.push_str(
        "<style>body{font-family:system-ui,sans-serif;max-width:50rem;margin:2rem auto;padding:0 1rem;line-height:1.5}\
         code,pre{background:#f3f3f3;padding:.1rem .3rem}pre{padding:.6rem;overflow-x:auto}\
         table{border-collapse:collapse;width:100%}th,td{text-align:left;vertical-align:top;padding:.3rem .6rem .3rem 0}\
         td:nth-child(3),td[colspan]{overflow-wrap:anywhere}@media (max-width:30rem){table{font-size:.85rem}}\
         tbody{border-top:1px solid #8886}td ul{margin:0;padding-left:1.2rem}\
         @media (prefers-color-scheme:dark){body{background:#111;color:#ddd}code,pre{background:#222}\
         a:link{color:#8ab4f8}a:visited{color:#c58af9}}</style>",
    );
    html.push_str("</head><body>");
    html.push_str(&format!("<h1>{}</h1>", esc(title)));
    if let Some(desc) = &manifest.site.description {
        html.push_str(&format!("<p>{}</p>", esc(desc)));
    }
    html.push_str(
        "<p><strong>This is a CPAN overlay, not CPAN itself.</strong> It serves the public CPAN \
         index with the explicit amendments listed below; everything else comes from upstream.</p>",
    );

    html.push_str("<h2>Use it</h2><pre>");
    html.push_str(&esc(&format!("cpanm --from {url} Some::Module")));
    html.push_str("</pre>");

    if !manifest.distributions.is_empty() {
        html.push_str(
            "<h2>Distributions</h2><table><thead><tr><th scope=\"col\">Distribution</th>\
             <th scope=\"col\">Version</th><th scope=\"col\">Download</th>\
             <th scope=\"col\">Replaces</th></tr></thead>",
        );
        let mut entries: Vec<_> = manifest.distributions.iter().collect();
        entries.sort_by_cached_key(|e| e.name().to_ascii_lowercase());
        for e in entries {
            html.push_str(&row(e));
        }
        html.push_str("</table>");
    }
    html.push_str(&format!(
        "<footer><p><small>Powered by <a href=\"{REPO_URL}\">CPAN Overlay</a> {}</small></p></footer>\
         </body></html>\n",
        crate::VERSION
    ));
    html
}

/// One distribution: a `tbody` holding its row and, below it, a full-width
/// row saying why it differs from upstream.
fn row(entry: &Entry) -> String {
    let (version, download, upstream, summary) = match entry {
        Entry::Release(d) => {
            let href = esc(&format!("/authors/id/{}", d.path));
            let download = format!(
                "<a href=\"{href}\">{}</a> (<a href=\"{href}.sha256\" title=\"{}\">SHA-256</a>)",
                esc(d.file_name()),
                esc(&d.sha256)
            );
            let patches: String = d
                .patches
                .iter()
                .map(|p| format!("<li>{}</li>", esc(&p.summary)))
                .collect();
            let summary = (!patches.is_empty()).then(|| format!("<ul>{patches}</ul>"));
            (esc(&d.version), download, &d.upstream, summary)
        }
        Entry::Suppressed(s) => (
            "Suppressed".to_string(),
            "&mdash;".to_string(),
            &s.upstream,
            Some(esc(&s.rationale)),
        ),
    };
    let replaces = upstream.as_ref().map_or("&mdash;".to_string(), |u| {
        format!(
            "<a href=\"{}\">{}</a>",
            esc(&format!("/authors/id/{}", u.path)),
            esc(&u.version)
        )
    });
    // The name stays plain text; it will link to a details page.
    let mut html = format!(
        "<tbody><tr><td>{}</td><td>{version}</td><td>{download}</td><td>{replaces}</td></tr>",
        esc(entry.name())
    );
    if let Some(summary) = summary {
        html.push_str(&format!("<tr><td colspan=\"4\">{summary}</td></tr>"));
    }
    html.push_str("</tbody>");
    html
}

fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_metadata() {
        let mut v: serde_json::Value =
            serde_json::from_str(include_str!("../tests/fixtures/manifest.json")).unwrap();
        v["site"]["title"] = "<script>x</script>".into();
        let m = Manifest::from_json(&v.to_string()).unwrap();
        let html = render(&m);
        assert!(!html.contains("<script>"));
        assert!(html.contains("&lt;script&gt;"));
        assert!(html.contains("cpanm --from https://cpan.example.com Some::Module"));
        assert!(html.contains("Fix Perl 5.42 compatibility"));
        assert!(html.contains(
            "<a href=\"/authors/id/L/LO/LOCAL/Personal-Tools-0.01.tar.gz\">Personal-Tools-0.01.tar.gz</a>"
        ));
        assert!(html.contains("href=\"/authors/id/L/LO/LOCAL/Personal-Tools-0.01.tar.gz.sha256\""));
        // The patched release links to what it replaces; the personal one has nothing to.
        assert!(html.contains(
            "<td><a href=\"/authors/id/A/AU/AUTHOR/Foo-Bar-1.24.tar.gz\">1.24</a></td></tr>"
        ));
        assert!(html.contains("SHA-256</a>)</td><td>&mdash;</td></tr>"));
        assert!(html.contains("href=\"https://github.com/uperl/rust-cpan-overlay\""));
    }
    #[test]
    fn suppressed_rows() {
        let mut v: serde_json::Value =
            serde_json::from_str(include_str!("../tests/fixtures/manifest.json")).unwrap();
        v["distributions"] = serde_json::json!([
            {"name": "Foo-Bar", "kind": "suppressed", "rationale": "Eats <files>",
             "upstream": {"path": "A/AU/AUTHOR/Foo-Bar-1.24.tar.gz", "version": "1.24"}},
            {"name": "Baz", "kind": "suppressed", "rationale": "Deprecated"}
        ]);
        let html = render(&Manifest::from_json(&v.to_string()).unwrap());
        let foo = "<tr><td>Foo-Bar</td><td>Suppressed</td><td>&mdash;</td>\
                   <td><a href=\"/authors/id/A/AU/AUTHOR/Foo-Bar-1.24.tar.gz\">1.24</a></td></tr>\
                   <tr><td colspan=\"4\">Eats &lt;files&gt;</td></tr>";
        let baz = "<tr><td>Baz</td><td>Suppressed</td><td>&mdash;</td><td>&mdash;</td></tr>\
                   <tr><td colspan=\"4\">Deprecated</td></tr>";
        assert!(html.find(baz).unwrap() < html.find(foo).unwrap(), "{html}");
        assert!(!html.contains("SHA-256"));
    }
}
