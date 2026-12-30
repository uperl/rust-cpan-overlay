#!/bin/sh
# Build the example artifacts and the Viceroy Config Store / KV fixtures.
#
#   examples/viceroy/prepare.sh && fastly compute serve
#
# Produces (git-ignored):
#   examples/viceroy/artifacts/*.tar.gz   example distributions
#   examples/viceroy/config-store.json    Config Store contents
#   examples/viceroy/kv-store.json        KV store contents
set -eu

here=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir -p "$here/artifacts"

pack() { # pack <dir-name>: deterministic tarball of $work/<dir-name>
  tar -C "$work" --sort=name --mtime='2026-11-26 00:00:00Z' --owner=0 --group=0 --numeric-owner \
    -cf - "$1" | gzip -n -9 > "$here/artifacts/$1.tar.gz"
}

# Personal distribution, built from the template in src/.
cp -R "$here/src/Personal-Tools-0.01" "$work/"
pack Personal-Tools-0.01

# An earlier release, which only the catalog has.
cp -R "$here/src/Personal-Tools-0.01" "$work/Personal-Tools-0.001"
sed -i.bak "s/0\.01/0.001/" "$work/Personal-Tools-0.001/lib/Personal/Tools.pm" "$work/Personal-Tools-0.001/META.json"
rm -f "$work/Personal-Tools-0.001/lib/Personal/Tools.pm.bak" "$work/Personal-Tools-0.001/META.json.bak"
pack Personal-Tools-0.001

# Patched distribution: upstream File-Which 1.27 with a version bump.
# 1.2701, not 1.27.1: under Perl version rules 1.27.1 sorts *below* 1.27.
curl -fsSL -o "$work/upstream.tar.gz" https://cpan.metacpan.org/authors/id/P/PL/PLICEASE/File-Which-1.27.tar.gz
tar -C "$work" -xzf "$work/upstream.tar.gz"
mv "$work/File-Which-1.27" "$work/File-Which-1.2701"
(
  cd "$work/File-Which-1.2701"
  sed -i.bak "s/'1\.27'/'1.2701'/; s/^version 1\.27\$/version 1.2701/" lib/File/Which.pm
  sed -i.bak 's/"1\.27"/"1.2701"/' Makefile.PL META.json
  sed -i.bak "s/^version: '1\.27'/version: '1.2701'/" META.yml
  { sed -n 1,2p Changes; printf '1.2701    2026-11-26\n  - CPAN Overlay example patch (version bump only)\n\n'; sed '1,2d' Changes; } > Changes.new
  mv Changes.new Changes
  rm -f lib/File/Which.pm.bak Makefile.PL.bak META.json.bak META.yml.bak
)
pack File-Which-1.2701

# Fill archive sizes and digests into the manifest and publish it as
# generation "example-1".
manifest=$(cargo run --quiet --locked --manifest-path "$here/../../Cargo.toml" \
  -p cpan-overlay-core --example archive-metadata -- "$here/manifest.json" "$here/artifacts" | jq -c .)
[ -n "$manifest" ]

# Catalog 1 has what the manifest selects, and three more: an old release in the
# KV store, one that is stored elsewhere (here just CPAN) and one that was
# withdrawn, so that only its digest is left.
sha256() { sha256sum "$1" | cut -d ' ' -f 1; }
catalog=$(printf '%s' "$manifest" | jq -ac \
  --arg old "$(sha256 "$here/artifacts/Personal-Tools-0.001.tar.gz")" \
  --arg http "$(sha256 "$work/upstream.tar.gz")" '
  def dir: "L/LO/LOCAL/";
  {
    catalog_version: 1,
    namespace: "LOCAL",
    backends,
    artifacts: ([.distributions[]
      | {name, version, path, backend, object, sha256, size, md5, md5_ungz, sha256_ungz, mtime}
      | with_entries(select(.value != null))
    ] + [
      {name: "Personal-Tools", version: "0.001", path: (dir + "Personal-Tools-0.001.tar.gz"),
       backend: "local-kv", object: "Personal-Tools-0.001.tar.gz", sha256: $old},
      {name: "File-Which", version: "1.27", path: (dir + "File-Which-1.27.tar.gz"),
       backend: "cpan", object: "authors/id/P/PL/PLICEASE/File-Which-1.27.tar.gz", sha256: $http},
      {name: "Personal-Tools", version: "0.002", path: (dir + "Personal-Tools-0.002.tar.gz"),
       sha256: ("0" * 64),
       withdrawn: {date: "2026-12-01", category: "other", note: "Use 0.01 or later"}}
    ])
  }')
[ -n "$catalog" ]
[ ${#catalog} -le 8000 ] || { echo "the catalog needs more than one part" >&2; exit 1; }

jq -n --arg m "$manifest" --arg c "$catalog" \
  --arg sha "$(printf '%s' "$catalog" | sha256sum | cut -d ' ' -f 1)" '{
  active: "example-1",
  "manifest_example-1": $m,
  catalog_mode: "required",
  catalog: "1",
  catalog_1: ({parts: 1, sha256: $sha} | tojson),
  catalog_1_0: $c
}' > "$here/config-store.json"

jq -n '{
  "Personal-Tools-0.001.tar.gz": {file: "examples/viceroy/artifacts/Personal-Tools-0.001.tar.gz"},
  "Personal-Tools-0.01.tar.gz": {file: "examples/viceroy/artifacts/Personal-Tools-0.01.tar.gz"},
  "File-Which-1.2701.tar.gz": {file: "examples/viceroy/artifacts/File-Which-1.2701.tar.gz"}
}' > "$here/kv-store.json"

echo "prepared: $(ls "$here/artifacts")"
