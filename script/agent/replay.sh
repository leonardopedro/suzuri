#!/usr/bin/env bash
# Closed-vocabulary replay of a preview scenario.
#
#   script/agent/replay.sh demo
#   script/agent/replay.sh scenarios/demo.txt
#
# Scenario lines:
#   doc <path>                 copy a fixture into the work directory
#   apply <patch>              apply a unified diff there
#   expect <assertion>         check the --semantic JSON report
#
# Assertions: formulas, formula <n> ok|error, figures,
# figure <id> w|h|kind == <value>, defs, dangling,
# refs unresolved, cites unresolved, diag.
set -euo pipefail

HERE="$(cd "$(dirname "$(readlink -f "$0")")" && pwd)"
SCENARIO="${1:?usage: replay.sh <scenario>}"
if [ ! -f "$SCENARIO" ]; then
  if [ -f "$HERE/scenarios/$SCENARIO" ]; then
    SCENARIO="$HERE/scenarios/$SCENARIO"
  elif [ -f "$HERE/scenarios/$SCENARIO.txt" ]; then
    SCENARIO="$HERE/scenarios/$SCENARIO.txt"
  else
    echo "replay: no such scenario: $1" >&2
    exit 1
  fi
fi
SCENARIO_DIR="$(cd "$(dirname "$SCENARIO")" && pwd)"
CACHE="${XDG_CACHE_HOME:-$HOME/.cache}/suzuri-debug"
mkdir -p "$CACHE"
WORKDIR="$CACHE/agent-replay.$$"
mkdir -p "$WORKDIR"
trap 'rm -rf "$WORKDIR"' EXIT

WORK_FILE=""

while IFS= read -r raw || [ -n "$raw" ]; do
  line="${raw%%#*}"
  line="$(printf '%s' "$line" | sed 's/^[[:space:]]*//; s/[[:space:]]*$//')"
  [ -z "$line" ] && continue

  verb="${line%% *}"
  if [ "$verb" = "$line" ]; then
    rest=""
  else
    rest="${line#* }"
  fi

  case "$verb" in
    doc)
      src="$SCENARIO_DIR/$rest"
      [ -f "$src" ] || { echo "replay: missing fixture: $src" >&2; exit 1; }
      name="$(basename "$src")"
      cp "$src" "$WORKDIR/$name"
      doc_dir="$(dirname "$src")"
      if [ -f "$doc_dir/refs.bib" ] && [ "$name" != "refs.bib" ]; then
        cp "$doc_dir/refs.bib" "$WORKDIR/refs.bib"
      fi
      WORK_FILE="$WORKDIR/$name"
      echo "ok doc $rest"
      ;;

    apply)
      patch_file="$SCENARIO_DIR/$rest"
      [ -f "$patch_file" ] || { echo "replay: missing patch: $patch_file" >&2; exit 1; }
      [ -n "$WORK_FILE" ] || { echo "replay: apply before doc" >&2; exit 1; }
      if ! patch --silent -d "$WORKDIR" -p0 < "$patch_file"; then
        echo "replay: patch failed: $rest" >&2
        exit 1
      fi
      echo "ok apply $rest"
      ;;

    expect)
      [ -n "$WORK_FILE" ] || { echo "replay: expect before doc" >&2; exit 1; }
      observation="$("$HERE/preview.sh" "$WORK_FILE" --semantic)" || {
        echo "replay: preview failed for $rest" >&2
        exit 1
      }
      if ! printf '%s' "$observation" | python3 -c '
import json, math, re, sys

report = json.load(sys.stdin)
line = sys.argv[1]
tokens = line.split()
if not tokens:
    sys.exit(1)
verb, args = tokens[0], tokens[1:]

def fail(message):
    print(f"FAIL expect {line}: {message}", file=sys.stderr)
    sys.exit(1)

def parse_count(args, what):
    if len(args) == 2 and args[0] == "==":
        return int(args[1])
    if len(args) == 1:
        return int(args[0])
    fail(f"{what}: want N or == N, got {args!r}")

def parse_value(args):
    if len(args) == 2 and args[0] == "==":
        return args[1]
    if len(args) == 1:
        return args[0]
    fail(f"want [==] VALUE, got {args!r}")

if verb in ("formulas", "figures", "defs", "dangling", "diag"):
    if verb in ("formulas", "figures", "diag"):
        actual = len(report.get(verb if verb != "diag" else "diagnostics", []))
    else:
        actual = len(report.get("semantic", {}).get(verb, []))
    want = parse_count(args, verb)
    if actual != want:
        fail(f"got {actual}, want {want}")

elif verb == "formula":
    if len(args) < 2:
        fail("want formula <n> ok|error")
    index = int(args[0]) - 1
    want = args[1]
    if want == "==" and len(args) >= 3:
        want = args[2]
    formulas = report.get("formulas", [])
    if index < 0 or index >= len(formulas):
        fail(f"formula {args[0]}: out of range (have {len(formulas)})")
    ok = bool(formulas[index].get("ok"))
    if want == "ok" and not ok:
        fail(f"formula {args[0]}: error: {formulas[index].get('error')}")
    if want == "error" and ok:
        fail(f"formula {args[0]}: rendered ok, want error")
    if want not in ("ok", "error"):
        fail(f"want ok|error, got {want!r}")

elif verb == "figure":
    if len(args) < 3:
        fail("want figure <id> w|h|kind == <value>")
    fig_id, field = args[0], args[1]
    match = re.fullmatch(r"f(\d+)", fig_id)
    if not match:
        fail(f"bad figure id {fig_id!r} (want f0, f1, ...)")
    index = int(match.group(1))
    figures = report.get("figures", [])
    if index >= len(figures):
        fail(f"figure {fig_id}: out of range (have {len(figures)})")
    want = parse_value(args[2:])
    actual = figures[index].get(field)
    if field in ("w", "h"):
        if not math.isclose(float(actual), float(want)):
            fail(f"got {actual!r}, want {want!r}")
    elif str(actual) != want:
        fail(f"got {actual!r}, want {want!r}")

elif verb in ("refs", "cites"):
    if not args or args[0] != "unresolved":
        fail(f"want {verb} unresolved == N")
    actual = len(report.get("semantic", {}).get(verb, {}).get("unresolved", []))
    want = parse_count(args[1:], f"{verb} unresolved")
    if actual != want:
        fail(f"got {actual}, want {want}")

else:
    fail(f"unknown assertion {verb!r}")
' "$rest"; then
        exit 1
      fi
      echo "ok expect $rest"
      ;;

    *)
      echo "replay: unknown verb: $verb" >&2
      exit 2
      ;;
  esac
done < "$SCENARIO"
