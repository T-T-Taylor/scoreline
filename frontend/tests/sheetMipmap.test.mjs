import assert from "node:assert/strict";
import test from "node:test";
import {
  mipDimensions,
  mipLevelFor,
} from "../src/lib/sheetMipmap.ts";

test("small preview bands pick a mip level that keeps minification under 2x", () => {
  const stripHeight = 576;
  // Reported feedback band: ~100 px tall on a 576 px strip.
  const level = mipLevelFor(stripHeight, 121);
  assert.equal(level, 2);
  const { width, height } = mipDimensions(39255, stripHeight, level);
  assert.equal(height, 144);
  assert.equal(width, 9813);
  assert.ok(height >= 121 && height / 121 <= 2);
});

test("every band height stays within the 2x minification invariant", () => {
  const stripHeight = 576;
  for (let band = 1; band <= 900; band++) {
    const level = mipLevelFor(stripHeight, band);
    const { height } = mipDimensions(1000, stripHeight, level);
    assert.ok(height >= Math.min(band, stripHeight), `band ${band}`);
    assert.ok(height / band <= 2.000001, `band ${band}: ${height}/${band}`);
    if (band > stripHeight) assert.equal(level, 0);
  }
});

test("large or upscaled bands use the full-resolution strip", () => {
  assert.equal(mipLevelFor(576, 576), 0);
  assert.equal(mipLevelFor(576, 1000), 0);
  assert.equal(mipLevelFor(576, 288), 1);
  assert.equal(mipLevelFor(576, 289), 0);
});

test("mip dimensions halve and never collapse to zero", () => {
  assert.deepEqual(mipDimensions(39255, 576, 0), { width: 39255, height: 576 });
  assert.deepEqual(mipDimensions(39255, 576, 4), { width: 2453, height: 36 });
  assert.deepEqual(mipDimensions(5, 3, 10), { width: 1, height: 1 });
  assert.equal(mipLevelFor(0, 100), 0);
  assert.equal(mipLevelFor(576, 0), 0);
});
