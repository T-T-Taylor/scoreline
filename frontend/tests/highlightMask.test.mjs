import assert from "node:assert/strict";
import test from "node:test";
import { decodeHighlightMaskRgba } from "../src/lib/highlightMask.ts";

test("decodes the row-major LSB-first bitset into opaque pixels", () => {
  // 3x3 box with pixels (0,0), (2,0), (1,1), (2,2) -> indices 0,2,4,8.
  const bytes = new Uint8Array(2);
  bytes[0] = (1 << 0) | (1 << 2) | (1 << 4);
  bytes[1] = 1 << 0;
  const mask = Buffer.from(bytes).toString("base64");
  const rgba = decodeHighlightMaskRgba(mask, 3, 3);
  assert.equal(rgba.length, 3 * 3 * 4);
  const lit = [];
  for (let i = 0; i < 9; i++) {
    if (rgba[i * 4 + 3] === 255) {
      assert.equal(rgba[i * 4], 255);
      lit.push([i % 3, Math.floor(i / 3)]);
    }
  }
  assert.deepEqual(lit, [
    [0, 0],
    [2, 0],
    [1, 1],
    [2, 2],
  ]);
});

test("ignores trailing bits past the bounding box", () => {
  const rgba = decodeHighlightMaskRgba(btoa("\xff"), 2, 2);
  let lit = 0;
  for (let i = 0; i < 4; i++) if (rgba[i * 4 + 3] === 255) lit++;
  assert.equal(lit, 4);
});

test("invalid or empty inputs yield an empty mask without throwing", () => {
  assert.equal(decodeHighlightMaskRgba("", 4, 4).length, 0);
  assert.equal(decodeHighlightMaskRgba("!!!", 2, 2).length, 2 * 2 * 4);
  assert.equal(decodeHighlightMaskRgba(btoa("\x01"), 0, 2).length, 0);
});
