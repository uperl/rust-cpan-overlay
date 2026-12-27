#!/bin/sh
# End-to-end check of the generated CHECKSUMS: serve the example overlay and
# install from it with `cpanm --mirror-only --verify`, then check that cpanm
# refuses an archive that does not match.
#
#   examples/viceroy/prepare.sh && examples/viceroy/verify.sh
#
# Needs the Fastly CLI, curl, cpanm and Module::Signature. PORT overrides the port (7677).
set -eu

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
url=http://127.0.0.1:${PORT:-7677}
work=$(mktemp -d)
server=
stop() {
  if [ -n "$server" ]; then
    kill "$server" 2>/dev/null || true
    wait "$server" 2>/dev/null || true
    server=
  fi
}
trap 'stop; rm -rf "$work"' EXIT
trap 'exit 1' INT TERM

start() {
  "$viceroy" -C fastly.toml --addr "${url#http://}" bin/main.wasm > "$work/server.log" 2>&1 &
  server=$!
  i=0
  until curl -fsS -o /dev/null "$url/" 2>/dev/null; do
    kill -0 "$server" 2>/dev/null || { cat "$work/server.log"; fail "server exited"; }
    i=$((i + 1)); [ $i -lt 60 ] || fail "server did not start"
    sleep 1
  done
}

fail() { echo "FAIL: $*" >&2; exit 1; }

# User settings such as --from would override the options below.
unset PERL_CPANM_OPT PERL_MM_OPT PERL_MB_OPT

# Without these cpanm only prints a warning and installs unverified.
perl -MModule::Signature -MDigest::SHA -e1 2>/dev/null || fail "cpanm --verify needs Module::Signature and Digest::SHA"
command -v cpansign >/dev/null || fail "cpanm --verify needs cpansign (from Module::Signature)"

install() { # install <name> <module>...: fresh cpanm home and library
  dir=$work/$1; shift
  PERL_CPANM_HOME=$dir/home cpanm --mirror "$url" --mirror-only --verify --verbose \
    --reinstall --notest --local-lib-contained "$dir/lib" "$@" > "$dir.log" 2>&1
}

cd "$root"
fastly compute build --non-interactive > "$work/build.log" 2>&1 || { cat "$work/build.log"; fail "build"; }
viceroy=$(find "${XDG_CONFIG_HOME:-$HOME/.config}/fastly" -type f -name viceroy 2>/dev/null | head -n 1)
[ -n "$viceroy" ] || viceroy=$(command -v viceroy) || fail "viceroy not found (run 'fastly compute serve' once)"
start

curl -fsS "$url/authors/id/L/LO/LOCAL/CHECKSUMS"

install good Personal::Tools File::Which || { cat "$work/good.log"; fail "verified install"; }
for f in Personal-Tools-0.01.tar.gz File-Which-1.2701.tar.gz; do
  grep -q "Checksum for $f: Verified!" "$work/good.log" || { cat "$work/good.log"; fail "$f was not verified"; }
  echo "ok: $f verified and installed"
done

# Same overlay, different archive bytes: cpanm must refuse to install.
artifact=$here/artifacts/Personal-Tools-0.01.tar.gz
stop
cp "$artifact" "$work/original"
trap 'stop; cp "$work/original" "$artifact"; rm -rf "$work"' EXIT
# Same length, one byte changed.
printf '\377' | dd of="$artifact" bs=1 seek=400 conv=notrunc 2>/dev/null
start
if install bad Personal::Tools; then cat "$work/bad.log"; fail "a modified archive was installed"; fi
grep -q "Checksum mismatch for Personal-Tools-0.01.tar.gz" "$work/bad.log" || { cat "$work/bad.log"; fail "expected a checksum mismatch"; }
echo "ok: modified archive rejected"
