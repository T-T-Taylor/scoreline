// Mip pyramid helpers for the preview's high-resolution sheet mask strips.
//
// A strip is several thousand pixels wide and a few hundred tall; the live
// band is often 100–200 px tall. Letting Canvas 2D downscale 8–16× in one
// drawImage pass point-samples thin staff/bar lines, so some darken or drop
// out entirely. Editor.svelte builds a power-of-two pyramid by repeated
// halving and samples the smallest level that is still >= the band height,
// keeping every draw's minification ratio at or below 2× (where bilinear
// filtering averages the whole footprint).

export interface MipSize {
  width: number;
  height: number;
}

function nextMipDimension(value: number): number {
  return Math.max(1, Math.floor(value / 2));
}

/** Dimensions of a strip's mip level, matching the repeated halving used
 *  when the pyramid is built. */
export function mipDimensions(
  width: number,
  height: number,
  level: number,
): MipSize {
  let w = Math.max(1, Math.floor(width));
  let h = Math.max(1, Math.floor(height));
  for (let i = 0; i < level; i++) {
    w = nextMipDimension(w);
    h = nextMipDimension(h);
  }
  return { width: w, height: h };
}

/** Highest mip level whose height is still at least the destination band
 *  height (so we never upscale). Invalid/non-positive inputs stay on level 0. */
export function mipLevelFor(stripHeight: number, bandHeight: number): number {
  if (!(stripHeight > 0) || !(bandHeight > 0)) return 0;
  let level = 0;
  let height = Math.max(1, Math.floor(stripHeight));
  while (height > 1) {
    const next = nextMipDimension(height);
    if (next < bandHeight) break;
    height = next;
    level++;
  }
  return level;
}
