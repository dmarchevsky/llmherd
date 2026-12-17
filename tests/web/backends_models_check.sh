#!/bin/sh
# Headless demo-mode pass over the model rows on the Backends page: splices
# tests/web/backends_models_check.driver.js into a copy of the dashboard
# bundle, runs it in headless Chromium, prints the ASSERT lines and exits
# non-zero on any models-fold-* failure. cargo test never loads the driver —
# this is how it runs (playbook: implement).
set -eu
root=$(git rev-parse --show-toplevel)
web=$root/src/web
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

# The served app resolves primer.css and icons.js at the page root; the
# checkout keeps them in vendor/ — flatten them beside the copy.
cp "$web/index.html" "$web/app.css" "$web/app.js" "$web/demo.js" "$web/login.js" "$tmp/"
cp "$web"/vendor/* "$tmp/" 2>/dev/null || true
cp "$web"/*.png "$tmp/" 2>/dev/null || true

python3 - "$tmp" "$root" <<'PY'
import sys
tmp, root = sys.argv[1:3]
drv = open(f"{root}/tests/web/backends_models_check.driver.js").read()
p = f"{tmp}/index.html"
html = open(p).read()
open(p, "w").write(html.replace("</body>", f"<script>\n{drv}\n</script></body>", 1))
PY

# Any headless Chromium will do: a distro package on PATH, else the Playwright
# headless shell this repo's screenshots use.
chrome=""
for c in chromium chromium-browser google-chrome; do
  if command -v "$c" >/dev/null 2>&1; then chrome=$c; break; fi
done
if [ -z "$chrome" ]; then
  shell=$(ls "$HOME"/.cache/ms-playwright/chromium_headless_shell-*/chrome-headless-shell-linux64/chrome-headless-shell 2>/dev/null | tail -1)
  [ -n "$shell" ] && chrome="$shell"
fi
if [ -z "$chrome" ]; then
  echo "backends_models_check: SKIP — no chromium, chromium-browser, google-chrome or chrome-headless-shell found"
  exit 0
fi

headless=""
case "$chrome" in
  *chrome-headless-shell) ;;                       # the shell is always headless
  *) headless="--headless" ;;
esac

out=$("$chrome" $headless --no-sandbox --disable-gpu --enable-logging=stderr \
  --virtual-time-budget=20000 --window-size=1280,800 --user-data-dir="$tmp/ud" \
  --screenshot="$tmp/backends.png" "file://$tmp/index.html?demo=1" 2>&1)
printf '%s\n' "$out" | grep -E 'ASSERT ' || true
if printf '%s\n' "$out" | grep -q 'ASSERT FAIL models-fold-'; then
  echo "backends_models_check: FAILED"
  exit 1
fi
n=$(printf '%s\n' "$out" | grep -c 'ASSERT PASS models-fold-' || true)
[ "$n" -gt 0 ] || { echo "backends_models_check: silent — no PASS models-fold-* line (crash before the asserts?)"; exit 1; }
echo "backends_models_check: green ($n asserts)"
