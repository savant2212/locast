// Generates the PWA manifest icons (static/icon-*.png) with zero
// dependencies: a minimal PNG encoder (zlib is built into Node) and a
// distance-field radio-wave glyph. Re-run after palette changes:
//   node scripts/make-icons.mjs
//
// Glyph: a salmon dot with three magenta arcs radiating right — the
// "personal radio" mark. The maskable variant scales the glyph into
// the 80% safe zone so Chrome can crop it for any shape.

import { deflateSync } from "node:zlib";
import { writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const OUT = join(dirname(fileURLToPath(import.meta.url)), "..", "static");

// ------------------------------------------------------------- PNG writer
const CRC_TABLE = (() => {
  const t = new Uint32Array(256);
  for (let n = 0; n < 256; n++) {
    let c = n;
    for (let k = 0; k < 8; k++) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1;
    t[n] = c >>> 0;
  }
  return t;
})();

function crc32(buf) {
  let c = 0xffffffff;
  for (const b of buf) c = CRC_TABLE[(c ^ b) & 0xff] ^ (c >>> 8);
  return (c ^ 0xffffffff) >>> 0;
}

function chunk(type, data) {
  const len = Buffer.alloc(4);
  len.writeUInt32BE(data.length);
  const body = Buffer.concat([Buffer.from(type, "ascii"), data]);
  const crc = Buffer.alloc(4);
  crc.writeUInt32BE(crc32(body));
  return Buffer.concat([len, body, crc]);
}

function png(width, height, rgba) {
  const sig = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);
  const ihdr = Buffer.alloc(13);
  ihdr.writeUInt32BE(width, 0);
  ihdr.writeUInt32BE(height, 4);
  ihdr[8] = 8; // bit depth
  ihdr[9] = 6; // color type: RGBA
  // one filter byte (0 = none) per scanline
  const raw = Buffer.alloc((width * 4 + 1) * height);
  for (let y = 0; y < height; y++) {
    raw[y * (width * 4 + 1)] = 0;
    rgba.copy(raw, y * (width * 4 + 1) + 1, y * width * 4, (y + 1) * width * 4);
  }
  return Buffer.concat([
    sig,
    chunk("IHDR", ihdr),
    chunk("IDAT", deflateSync(raw, { level: 9 })),
    chunk("IEND", Buffer.alloc(0)),
  ]);
}

// -------------------------------------------------------------- glyph math
const BG = [0x10, 0x10, 0x14, 255];
const ARC = [0xc9, 0x5b, 0xbf, 255]; // brightened brand magenta for dark bg
const DOT = [0xff, 0x8f, 0x8f, 255];

const clamp01 = (v) => (v < 0 ? 0 : v > 1 ? 1 : v);
const mix = (a, b, t) => a.map((v, i) => Math.round(v + (b[i] - v) * t));

// coverage of a stroked arc: circle radius R around (cx,cy), stroke w,
// angular span [-spread, +spread] around the +x axis.
function arcCoverage(x, y, cx, cy, R, w, spread) {
  const dx = x - cx;
  const dy = y - cy;
  const dist = Math.hypot(dx, dy);
  const ring = Math.abs(dist - R) - w / 2; // <0 inside stroke
  const ang = Math.abs(Math.atan2(dy, dx));
  const cap = ang - spread; // angular end-caps
  const s = Math.max(ring, cap * dist); // approx sdf of the wedge
  const aa = 1.2; // px anti-alias band
  return clamp01(0.5 - s / aa);
}

function circleCoverage(x, y, cx, cy, r) {
  return clamp01(0.5 - (Math.hypot(x - cx, y - cy) - r) / 1.2);
}

function render(size, { safeScale }) {
  const buf = Buffer.alloc(size * size * 4);
  // Glyph anchor point; arcs open toward the right.
  const cx = size * (0.5 - 0.22 * safeScale);
  const cy = size * 0.5;
  const u = size * safeScale; // unit for proportions
  const dotR = 0.075 * u;
  const stroke = 0.052 * u;
  const spread = (55 * Math.PI) / 180;
  const radii = [0.2, 0.33, 0.46].map((r) => r * u);
  for (let y = 0; y < size; y++) {
    for (let x = 0; x < size; x++) {
      let px = BG;
      for (const R of radii) {
        const c = arcCoverage(x + 0.5, y + 0.5, cx, cy, R, stroke, spread);
        if (c > 0) px = mix(px, ARC, c);
      }
      const cd = circleCoverage(x + 0.5, y + 0.5, cx, cy, dotR);
      if (cd > 0) px = mix(px, DOT, cd);
      const o = (y * size + x) * 4;
      buf[o] = px[0];
      buf[o + 1] = px[1];
      buf[o + 2] = px[2];
      buf[o + 3] = px[3];
    }
  }
  return buf;
}

for (const [name, size, safeScale] of [
  ["icon-192.png", 192, 1],
  ["icon-512.png", 512, 1],
  ["icon-maskable-192.png", 192, 0.72],
  ["icon-maskable-512.png", 512, 0.72],
]) {
  const file = join(OUT, name);
  writeFileSync(file, png(size, size, render(size, { safeScale })));
  console.log(`wrote ${name} (${size}x${size})`);
}