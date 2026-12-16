#!/usr/bin/env bash
# Called by run.sh (T = its work dir). mk.sh SHA_CHAR [branch] [prev] [files...] : fake commit SHA (40 x char), point branch at it, add compare from prev
cd "${T:?T (work dir) must be set by run.sh}"; c=$1; br=${2:-}; prev=${3:-}; shift 3 2>/dev/null
sha=$(printf "$c%.0s" {1..40}); R=Ritze03/simple-screensharing
mkdir -p srv/api/repos/$R/commits srv/api/repos/$R/compare srv/code/$R/zip
rm -rf zp; D=zp/Ritze03-simple-screensharing-${sha:0:7}; mkdir -p $D/client/packaging/windows; echo "[workspace]" > $D/Cargo.toml; echo "v$c" > $D/marker
find zp -type f -exec touch -d '9 hours ago' {} +   # like GitHub's zips: every install case also proves the files get a fresh date
(cd zp && rm -f x.zip && zip -q -r x.zip . && mv x.zip ../srv/code/$R/zip/$sha)
[ -n "$br" ] && printf %s $sha > srv/api/repos/$R/commits/$br
if [ -n "$prev" ]; then psha=$(printf "$prev%.0s" {1..40}); fl=""; for f in "$@"; do fl="$fl{\"filename\":\"$f\"},"; done
  echo "{\"files\":[${fl%,}]}" > srv/api/repos/$R/compare/$psha...$sha; fi
