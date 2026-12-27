// Quality-selection checks (task 6.3): bundles the pure `ts/quality.ts`
// module with esbuild (in-memory) and asserts the Decision-5 ladder rules
// in plain node — no browser needed. Run: `npm test`.
import assert from "node:assert/strict";
import { build } from "esbuild";

const result = await build({
  entryPoints: ["ts/quality.ts"],
  bundle: true,
  format: "esm",
  write: false,
});
const code = result.outputFiles[0].text;
const mod = await import(
  `data:text/javascript;base64,${Buffer.from(code).toString("base64")}`
);
const { selectQuality, updateMeasured, LADDER_KBPS, DEFAULT_KBPS } = mod;

// Ladder mirrors the server config defaults.
assert.deepEqual([...LADDER_KBPS], [64, 128, 192, 256]);
assert.equal(DEFAULT_KBPS, 192);

// No measurement (yet) → the default rung (192 kbps).
assert.equal(selectQuality(null), 192);
assert.equal(selectQuality(NaN), 192);
assert.equal(selectQuality(0), 192);
assert.equal(selectQuality(-5), 192);

// Ample bandwidth → the archive-parity rung (higher than default).
// Rung byte rates: 64→8 KB/s, 128→16, 192→24, 256→32. A rung is chosen
// when kbps×125 ≤ bps × 0.8.
assert.equal(selectQuality(5_000_000), 256); // 4 MB/s target
assert.equal(selectQuality(50_000), 256); // 40 KB/s target ≥ 32
assert.equal(selectQuality(40_000), 256); // boundary: target == 32 KB/s

// Mid links select *below* the default (scarcity rungs):
assert.equal(selectQuality(35_000), 192); // 28 KB/s target: 192 fits, 256 not
assert.equal(selectQuality(25_000), 128); // 20 KB/s target: 128 fits, 192 not
assert.equal(selectQuality(20_000), 128); // boundary: target == 16 KB/s
assert.equal(selectQuality(19_999), 64); // just under the 128 boundary

// Slow links → the lowest rung (scarcity floor):
assert.equal(selectQuality(15_000), 64); // 12 KB/s target < 16
assert.equal(selectQuality(8_000), 64); // 6.4 KB/s: nothing fits → floor

// EWMA: first sample seeds, later samples blend, invalid ignored.
assert.equal(updateMeasured(null, 1000), 1000);
assert.equal(updateMeasured(null, -1), null);
assert.equal(updateMeasured(null, NaN), null);
assert.equal(updateMeasured(1000, 0), 1000);
assert.equal(updateMeasured(100, 200, 0.5), 150);
const blended = updateMeasured(100_000, 200_000);
assert.ok(blended > 100_000 && blended < 200_000, "blend between samples");
// A sustained slow sample drags the estimate into scarcity territory:
const dragged = updateMeasured(updateMeasured(20_000, 5_000), 5_000);
assert.ok(dragged < 20_000, "slow samples lower the estimate");
assert.equal(selectQuality(dragged), 64);

console.log("quality selection checks passed");