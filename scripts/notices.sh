#!/bin/bash
# SPDX-FileCopyrightText: Copyright 2026  Heinz Wiesinger, Amsterdam, The Netherlands
# SPDX-License-Identifier: GPL-3.0-or-later
#
# Generates THIRD-PARTY-NOTICES.html: the licences of the crates Ren and
# its Servo helper are built from (cargo-about's JSON for both
# workspaces, merged with jq: cargo-about's templates take one workspace,
# and the two can't be one), the libraries vendored inside crates
# (SpiderMonkey's, in mozjs_sys), and what isn't a crate
# (notices/header.html). Needs cargo-about and jq.
#
#     scripts/notices.sh [--check]
#
# --check compares with the committed file instead of writing it (CI,
# with the same cargo-about version: 0.9.3). Offline after `cargo fetch`
# (so the result doesn't depend on the network). Where cargo-about finds
# no text with the crate's copyright, the crates list below gives it; a
# crate missing from it fails (see "The crates' own texts").

set -euo pipefail
cd "$(dirname "$0")/.."
root=$PWD
output=THIRD-PARTY-NOTICES.html
workspaces=(Cargo.toml crates/ren-servo/Cargo.toml)

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

for manifest in "${workspaces[@]}"; do
    cargo fetch --locked --manifest-path "$manifest"
    (cd "$(dirname "$manifest")" \
        && cargo about -L debug generate --format json --all-features --frozen -c "$root/about.toml" \
            2>> "$work/about.log") \
        >> "$work/reports.json" \
        || { cat "$work/about.log" >&2; exit 1; }
done

# The crates' own texts, where cargo-about finds none or the wrong ones:
# crate, version, licences (SPDX ids) and the files with their text, in
# the crate (crate:PATH, crate:PATH:FIRST-LAST for lines of it; a
# published version never changes) or in the repository (notices/crates/,
# from the crate's repository: the crate doesn't include it). The text
# replaces every one cargo-about found for those licences of the crate.
# - aws-lc-rs, aws-lc-sys, libm: one file with several licences.
# - dpi, sha1_smol: a file name cargo-about doesn't read as a licence.
# - ring: cargo-about's workaround no longer fits its LICENSE, so the
#   ISC headers of its source files come instead.
# - The rest have no licence file in the crate. seahash's repository had
#   none at 4.1.0 and void's at 1.0.2: the texts added later.
# - servo-script-bindings' BSD is PLY's (third_party/ply), whose licence
#   is only in its source files' comments.
# - wayland-protocols-plasma: its MIT is its own LICENSE.txt and one of
#   KDE's protocols, whose LICENSES/MIT.txt is REUSE's template (the
#   copyright is in the protocol's header).
: > "$work/crates.json"
while IFS='|' read -r name version ids sources; do
    manifest=$(jq -nr --arg name "$name" --arg version "$version" \
        'first(inputs | .licenses[].used_by[].crate | select(.name == $name and .version == $version) | .manifest_path) // empty' \
        "$work/reports.json")
    [[ -n "$manifest" ]] \
        || { echo "notices.sh: $name $version isn't in Cargo.lock: update its texts in the crates list" >&2; exit 1; }
    text=
    for source in $sources; do
        case $source in
            crate:*:*-*)
                spec=${source#crate:}
                lines=${spec#*:}
                part=$(sed -n "${lines%-*},${lines#*-}p" "$(dirname "$manifest")/${spec%%:*}") ;;
            crate:*) part=$(cat "$(dirname "$manifest")/${source#crate:}") ;;
            *) part=$(cat "$root/$source") ;;
        esac
        text+="${text:+$'\n\n'}$part"
    done
    jq -n --arg name "$name" --arg version "$version" --arg ids "$ids" --arg text "$text" \
        '{$name, $version, ids: ($ids | split(",")), $text}' >> "$work/crates.json"
done <<'CRATES'
alloc-stdlib|0.3.0|BSD-3-Clause|notices/crates/rust-alloc-no-stdlib.txt
aws-lc-rs|1.20.0|ISC|crate:LICENSE:188-202
aws-lc-sys|0.48.0|Apache-2.0,BSD-3-Clause,ISC|crate:LICENSE
dpi|0.1.2|MIT|crate:LICENSE-LIBM-MIT
libm|0.2.16|MIT|crate:LICENSE.txt:1-20 crate:LICENSE.txt:227-258
mozjs_icu_normalizer_data|153.6.0|Unicode-3.0|notices/crates/icu4x.txt
nom-language|0.1.0|MIT|notices/crates/nom.txt
qttypes|0.2.12|MIT|notices/crates/qmetaobject-rs.txt
ring|0.17.14|ISC|crate:LICENSE-other-bits
seahash|4.1.0|MIT|notices/crates/seahash.txt
servo-script-bindings|0.8.0|BSD-3-Clause|notices/crates/ply.txt
sha1_smol|1.0.1|BSD-3-Clause|crate:LICENSE
skia-bindings|0.157.0|MIT|notices/crates/rust-skia.txt
skia-safe|0.157.0|MIT|notices/crates/rust-skia.txt
taffy|0.15.1|MIT|notices/crates/taffy.txt
taffy|0.16.1|MIT|notices/crates/taffy.txt
void|1.0.2|MIT|notices/crates/rust-void.txt
wayland-protocols-plasma|0.3.12|MIT|crate:plasma-wayland-protocols/src/protocols/wayland-eglstream-controller.xml:4-4 crate:LICENSE.txt
wuff|0.2.10|MIT|notices/crates/wuff.txt
wuff-capi|0.2.0|MIT|notices/crates/wuff.txt
CRATES

# cargo-about says only in its debug log when it puts a licence's
# standard text in place of a crate's own: for the licences whose text
# has the copyright line, that loses the crate's authors (cargo-about
# #334). Those must be in the crates list, and no workaround may fail.
covered=$(jq -r '.ids[] as $id | "\($id) \(.name) \(.version)"' "$work/crates.json")
missing=$(sed -nE "s/.*unable to find text for license '(MIT|BSD-2-Clause|BSD-3-Clause|ISC|Zlib|Unicode-3.0)' for crate '([^ ]+) ([^']+)'.*/\1 \2 \3/p" "$work/about.log" \
    | sort -u | grep -vxF -f <(echo "$covered") || true)
# A crate's own file can be a template too (REUSE's LICENSES/), with
# <year> and <copyright holders> where the copyright belongs; not the GPL
# family's, whose appendix shows how to apply it.
missing+=$'\n'$(jq -nr --slurpfile crates "$work/crates.json" '
    inputs | .licenses[]
    | select((.id | test("GPL")) | not)
    | select(.text | test("<(year|owner|copyright holders?)>"; "i"))
    | .id as $id | .used_by[].crate | select(.source != null)
    | . as $crate
    | select(any($crates[]; .name == $crate.name and .version == $crate.version and (.ids | index($id))) | not)
    | "\($id) \(.name) \(.version)"' "$work/reports.json" | sort -u)
missing=$(sed '/^$/d' <<< "$missing" | sort -u)
workarounds=$(sed -E 's/\x1b\[[0-9;]*m//g' "$work/about.log" | grep -o "unable to apply workaround .*" | sort -u || true)
if [[ -n "$missing" || -n "$workarounds" ]]; then
    {
        [[ -z "$missing" ]] || printf 'notices.sh: no text with the copyright for (licence, crate):\n%s\nAdd them to the crates list.\n' "$missing"
        [[ -z "$workarounds" ]] || printf 'notices.sh: cargo-about %s\n' "$workarounds"
    } >&2
    exit 1
fi

# Libraries inside mozjs_sys (SpiderMonkey's source), which cargo-about
# can't see: name, what it is, and its licence file, in the crate
# (mozjs_sys:) or in the repository.
mozjs=$(cargo metadata --format-version 1 --frozen --manifest-path crates/ren-servo/Cargo.toml \
    | jq -r '.packages[] | select(.name == "mozjs_sys") | .manifest_path')
mozjs=$(dirname "$mozjs")
while IFS='|' read -r title about path; do
    path=${path/#mozjs_sys:/$mozjs/}
    jq -n --arg title "$title" --arg about "$about" --rawfile text "$path" \
        '{$title, $about, $text}' >> "$work/vendored.json"
done <<'VENDORED'
ICU|Unicode's internationalisation library, in SpiderMonkey for Intl and Unicode data (ICU 78).|notices/icu-78.txt
irregexp|V8's regular expression engine, in SpiderMonkey.|mozjs_sys:mozjs/js/src/irregexp/LICENSE.v8
double-conversion|Conversions between numbers and text, in SpiderMonkey.|mozjs_sys:mozjs/mfbt/double-conversion/LICENSE
fdlibm|The math functions of SpiderMonkey.|mozjs_sys:mozjs/modules/fdlibm/src/LICENSE
LZ4|Compression, in SpiderMonkey's support library (mozglue).|mozjs_sys:mozjs/mozglue/static/lz4/LICENSE
function2|Function wrappers, in SpiderMonkey's support code.|mozjs_sys:mozjs/third_party/function2/LICENSE.txt
VENDORED

# Each licence text once (compared without whitespace), with the crates
# using it: not Ren's own, which come from paths, not a registry.
program=$(cat <<'JQ'
# Quotes too, except in <pre> (where they're most of the escapes).
def escape: gsub("&"; "&amp;") | gsub("<"; "&lt;") | gsub(">"; "&gt;");
def escape_all: escape | gsub("\""; "&quot;") | gsub("'"; "&#x27;");
def pre:
    "<pre>"
    + (sub("^\n+"; "") | sub("\n+$"; "") | split("\n") | map(sub("\\s+$"; "")) | join("\n") | escape)
    + "</pre>";

def listed($id): . as [$name, $version]
    | any($crates[]; .name == $name and .version == $version and (.ids | index($id)));
([$reports[].licenses[] | {(.id): .name}] | add) as $names
| [
    ($reports[].licenses[]
     | .id as $id
     | {id, name, text,
        users: [.used_by[].crate | select(.source != null) | [.name, .version] | select(listed($id) | not)]}),
    ($crates[]
     | {id: (.ids | join(",")), name: (.ids | map($names[.] // .) | join(", ")), text,
        users: [[.name, .version]]})
    | select(.users != [])
    | .same = [.id, ([.text | splits("\\s+")] | map(select(. != "")) | join(" "))]
]
# Texts of one licence with the same first crate in the reports' order.
| to_entries
| map(.value + {order: .key})
| group_by(.same)
| map(.[0] + {users: (map(.users[]) | unique)})
| sort_by(.id, .users[0], .order) as $entries
| ($header | sub("\\s+$"; "")),
  "",
  "<h2>Libraries inside crates</h2>",
  "<p>SpiderMonkey, Servo's JavaScript engine, comes with libraries of its own in the crate mozjs_sys (listed below under its licence, the MPL 2.0):</p>",
  ($vendored[] | "<h3>\(.title | escape_all)</h3>", "<p>\(.about | escape_all)</p>", (.text | pre)),
  "",
  "<h2>Rust crates</h2>",
  "<p>The \([$entries[].users[]] | unique | length) crates Ren and its web page helper are built from, by licence text.</p>",
  ($entries[]
   | "<h3>\(.name | escape_all)</h3>",
     "<p>Used by \(.users | map(join(" ")) | join(", ") | escape_all).</p>",
     (.text | pre))
JQ
)
jq -nr --rawfile header notices/header.html \
    --slurpfile reports "$work/reports.json" --slurpfile vendored "$work/vendored.json" \
    --slurpfile crates "$work/crates.json" \
    "$program" > "$work/$output"

if [[ "${1:-}" == --check ]]; then
    cmp -s "$work/$output" "$output" \
        || { echo "$output doesn't match Cargo.lock: run \`just notices\`" >&2; exit 1; }
    echo "$output is up to date"
else
    mv "$work/$output" "$output"
    echo "$output: $(( $(stat -c %s "$output") / 1024 )) KiB"
fi
