// Decode a preview highlight's compact pixel mask into RGBA alpha bytes.
//
// Bundle schema 62 replaces each highlight's raw `pixels: [x, y][]` list
// (≈5 KB of JSON per notehead, 46 MB for a full book) with a bounding box
// and a base64 row-major bitset: bit `index = y * width + x`, LSB first
// within each byte. The editor expands it back to the exact notehead shape
// only when that highlight is first drawn.

export function decodeHighlightMaskRgba(
  mask: string,
  width: number,
  height: number,
): Uint8ClampedArray {
  if (!(width > 0) || !(height > 0) || !mask) return new Uint8ClampedArray(0);
  let binary: string;
  try {
    binary = atob(mask);
  } catch {
    return new Uint8ClampedArray(width * height * 4);
  }
  const total = width * height;
  const rgba = new Uint8ClampedArray(total * 4);
  for (let byteIndex = 0; byteIndex < binary.length; byteIndex++) {
    const byte = binary.charCodeAt(byteIndex);
    if (!byte) continue;
    const base = byteIndex * 8;
    for (let bit = 0; bit < 8; bit++) {
      if (!(byte & (1 << bit))) continue;
      const index = base + bit;
      if (index >= total) break;
      const offset = index * 4;
      rgba[offset] = 255;
      rgba[offset + 1] = 255;
      rgba[offset + 2] = 255;
      rgba[offset + 3] = 255;
    }
  }
  return rgba;
}
