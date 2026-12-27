// Vendored asset copy: htmx dist -> static/ (served as-is, not bundled).
import { copyFileSync, mkdirSync } from "node:fs";

mkdirSync("static", { recursive: true });
copyFileSync("node_modules/htmx.org/dist/htmx.min.js", "static/htmx.min.js");
console.log("[locast] vendored htmx.min.js -> static/");
