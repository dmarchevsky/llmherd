// Helper for tools/vendor_primer.sh: build src/web/vendor/icons.js from the
// 16px Octicon SVGs of a pinned @primer/octicons checkout.
//
//   node tools/vendor_icons.mjs <svg-dir> <out.js> <header-comment>
import fs from "node:fs";

// Icons in use across index.html, app.js and demo.js. Grow with the UI.
const NAMES = [
  "dashboard", "graph", "server", "package", "key", "stop", "log",
  "code-review", "gear", "sync", "three-bars", "x", "fold", "unfold",
  "filter", "check", "star", "star-fill", "arrow-left", "chevron-right",
  "chevron-down", "chevron-left", "triangle-left", "triangle-right",
  "copy", "eye", "eye-closed", "download", "flag", "list-unordered",
  "dot", "dot-fill", "rocket", "alert", "zap", "pencil",
  "trash", "plus", "search", "meter", "workflow", "history", "report",
  "play",
];

const [svgDir, outFile, header] = process.argv.slice(2);
let out = `/* ${header} */\n`;
out += "const ICO=(function(){const P={\n";
for (const n of NAMES) {
  const svg = fs.readFileSync(`${svgDir}/${n}-16.svg`, "utf8");
  // Some octicons are several <path> elements (copy = two sheets). An SVG path
  // may hold many subpaths, so join them — taking only the first drew half an
  // icon (the copy-key button showed a bare corner).
  const ds = [...svg.matchAll(/d="([^"]+)"/g)].map(m => m[1]);
  if (!ds.length) throw new Error(`no path data for ${n}`);
  const d = ds.join(" ");
  out += `  ${JSON.stringify(n)}: ${JSON.stringify(d)},\n`;
}
out += `};
function ico(name, cls) {
  const d = P[name] || P.x;
  return '<svg class="octi' + (cls ? " " + cls : "") +
    '" viewBox="0 0 16 16" width="16" height="16" fill="currentColor"' +
    ' aria-hidden="true"><path d="' + d + '"></path></svg>';
}
function hydrate(root) {
  (root || document).querySelectorAll("[data-i]").forEach((el) => {
    el.outerHTML = ico(el.dataset.i, el.className !== "octi-ph" ? el.className : "");
  });
}
if (typeof window !== "undefined") { window.ico = ico; window.hydrateIcons = hydrate; }
return { ico, hydrate, names: Object.keys(P) };
})();
`;
fs.writeFileSync(outFile, out);
console.log(`icons.js: ${NAMES.length} icons, ${out.length} bytes`);
