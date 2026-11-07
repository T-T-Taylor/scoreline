//! Ink-object extraction: the engraved page as discrete components.
//!
//! The strip is a picture of ink, but highlights need to own exact
//! pixels, not a predicted box. This module turns a band of strip
//! pixels into connected [`InkObject`]s: dark runs wider than a beam
//! or taller than a stem (staff lines, barlines, long stems) are
//! erased, the gaps their removal cut through real note ink are
//! bridged back, and what remains is flood-filled into components —
//! each carrying every pixel it covers, so a recolor that iterates an
//! object's pixel list paints the note and nothing else.
//!
//! The notehead snap (strip.rs) runs this same pipeline over a small
//! window around one predicted position; [`extract_objects`] runs it
//! once per whole band for the global object map notehead detection
//! matches against.

use image::RgbaImage;

/// Channel average below which a pixel counts as ink.
pub(crate) const INK_AVERAGE: i32 = 150;
/// Dark runs wider than this many staff spaces are horizontal line
/// ink (staff lines, long beams).
pub(crate) const LINE_RUN_WIDTH_SPACES: f32 = 3.0;
/// Dark runs taller than this many staff spaces are vertical line
/// ink (barlines, stems).
pub(crate) const LINE_RUN_HEIGHT_SPACES: f32 = 2.5;

/// One connected component of surviving ink.
#[derive(Debug, Clone, PartialEq)]
pub struct InkObject {
    /// Bounding box, strip pixels (inclusive).
    pub x0: i32,
    pub y0: i32,
    pub x1: i32,
    pub y1: i32,
    /// Every ink pixel of the object, `(x, y)` in strip coordinates —
    /// the exact membership an ink-true recolor iterates.
    pub pixels: Vec<(i32, i32)>,
}

impl InkObject {
    /// Object width, px.
    pub fn width(&self) -> f32 {
        (self.x1 - self.x0 + 1) as f32
    }

    /// Object height, px.
    pub fn height(&self) -> f32 {
        (self.y1 - self.y0 + 1) as f32
    }

    /// Mean of the object's pixels (bbox centre when somehow empty).
    pub fn centroid(&self) -> (f32, f32) {
        if self.pixels.is_empty() {
            return (
                (self.x0 + self.x1) as f32 * 0.5,
                (self.y0 + self.y1) as f32 * 0.5,
            );
        }
        let (mut sum_x, mut sum_y) = (0.0_f32, 0.0_f32);
        for (x, y) in &self.pixels {
            sum_x += *x as f32;
            sum_y += *y as f32;
        }
        let n = self.pixels.len() as f32;
        (sum_x / n, sum_y / n)
    }
}

/// The extraction pipeline over one canvas region: dark mask, line
/// erasure, bridging, components — returned in canvas coordinates.
pub(crate) fn extract_objects(
    canvas: &RgbaImage,
    x0: u32,
    y0: u32,
    w: u32,
    h: u32,
    space: f32,
) -> Vec<InkObject> {
    let mut ink = dark_mask(canvas, x0, y0, w, h);
    erase_line_runs(&mut ink, w as usize, h as usize, space);
    bridge_erased(&mut ink, w as usize, h as usize);
    let mut objects = components(&ink, w as usize, h as usize, space);
    for object in &mut objects {
        object.x0 += x0 as i32;
        object.y0 += y0 as i32;
        object.x1 += x0 as i32;
        object.y1 += y0 as i32;
        for pixel in &mut object.pixels {
            pixel.0 += x0 as i32;
            pixel.1 += y0 as i32;
        }
    }
    objects
}

/// Dark mask over a canvas region: channel average below
/// [`INK_AVERAGE`].
pub(crate) fn dark_mask(canvas: &RgbaImage, x0: u32, y0: u32, w: u32, h: u32) -> Vec<bool> {
    let stride = w as usize;
    let mut ink = vec![false; stride * h as usize];
    for (row, wy) in (y0..y0 + h).enumerate() {
        for (col, wx) in (x0..x0 + w).enumerate() {
            let pixel = canvas.get_pixel(wx, wy);
            let average = (i32::from(pixel[0]) + i32::from(pixel[1]) + i32::from(pixel[2])) / 3;
            ink[row * stride + col] = average < INK_AVERAGE;
        }
    }
    ink
}

/// Erases line-like ink so staff lines, barlines, stems, and beams
/// can neither chain unrelated symbols together nor drag an
/// object's bounds across the band.
pub(crate) fn erase_line_runs(ink: &mut [bool], w: usize, h: usize, space: f32) {
    let width_run = (space * LINE_RUN_WIDTH_SPACES).max(1.0) as usize;
    let height_run = (space * LINE_RUN_HEIGHT_SPACES).max(1.0) as usize;
    for row in 0..h {
        let base = row * w;
        let mut run = 0_usize;
        for col in 0..=w {
            let dark = col < w && ink[base + col];
            if dark {
                run += 1;
            } else {
                if run > width_run {
                    for cleared in col - run..col {
                        ink[base + cleared] = false;
                    }
                }
                run = 0;
            }
        }
    }
    for col in 0..w {
        let mut run = 0_usize;
        for row in 0..=h {
            let dark = row < h && ink[row * w + col];
            if dark {
                run += 1;
            } else {
                if run > height_run {
                    for cleared in row - run..row {
                        ink[cleared * w + col] = false;
                    }
                }
                run = 0;
            }
        }
    }
}

/// Re-bridges ink the erasure cut through: an erased pixel with ink
/// on both sides along the erased direction is where a notehead was
/// fused to the line — restore it. Bare line pixels have ink on one
/// side only and stay erased, so lines still cannot chain objects
/// together.
pub(crate) fn bridge_erased(ink: &mut [bool], w: usize, h: usize) {
    for row in 1..h.saturating_sub(1) {
        for col in 1..w.saturating_sub(1) {
            let index = row * w + col;
            if ink[index] {
                continue;
            }
            let bridges = (ink[index - w] && ink[index + w])
                || (ink[index - 1] && ink[index + 1]);
            if bridges {
                ink[index] = true;
            }
        }
    }
}

/// Whether an object is a line fragment rather than a symbol: wider
/// than a few noteheads or taller than a notehead stack, or thinner
/// than half a space in either direction. Run erasure removes whole
/// lines, but a line crossing another loses a slice and can survive
/// as exactly this shape.
fn line_like(object: &InkObject, space: f32) -> bool {
    object.width() > space * LINE_RUN_WIDTH_SPACES
        || object.height() > space * LINE_RUN_HEIGHT_SPACES
        || object.width().min(object.height()) < space * 0.5
}

/// Flood-fills the mask into objects (4-neighbour), dropping specks
/// smaller than half a staff space across and line fragments.
pub(crate) fn components(ink: &[bool], w: usize, h: usize, space: f32) -> Vec<InkObject> {
    let min_pixels = ((space * 0.5) * (space * 0.5)).max(4.0) as usize;
    let mut seen = vec![false; w * h];
    let mut objects: Vec<InkObject> = Vec::new();
    let mut stack: Vec<usize> = Vec::new();
    for seed in 0..w * h {
        if !ink[seed] || seen[seed] {
            continue;
        }
        let mut object = InkObject {
            x0: i32::MAX,
            y0: i32::MAX,
            x1: i32::MIN,
            y1: i32::MIN,
            pixels: Vec::new(),
        };
        stack.clear();
        stack.push(seed);
        seen[seed] = true;
        while let Some(current) = stack.pop() {
            let cx = (current % w) as i32;
            let cy = (current / w) as i32;
            object.x0 = object.x0.min(cx);
            object.y0 = object.y0.min(cy);
            object.x1 = object.x1.max(cx);
            object.y1 = object.y1.max(cy);
            object.pixels.push((cx, cy));
            for (dx, dy) in [(1_i32, 0), (-1, 0), (0, 1), (0, -1)] {
                let nx = cx + dx;
                let ny = cy + dy;
                if nx < 0 || ny < 0 || nx >= w as i32 || ny >= h as i32 {
                    continue;
                }
                let neighbour = (ny as usize) * w + nx as usize;
                if ink[neighbour] && !seen[neighbour] {
                    seen[neighbour] = true;
                    stack.push(neighbour);
                }
            }
        }
        if object.pixels.len() >= min_pixels && !line_like(&object, space) {
            objects.push(object);
        }
    }
    objects
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    const INK: Rgba<u8> = Rgba([20, 20, 20, 255]);
    const PAPER: Rgba<u8> = Rgba([255, 255, 255, 255]);

    fn fill_rect(canvas: &mut RgbaImage, x0: i64, y0: i64, x1: i64, y1: i64) {
        for y in y0..=y1 {
            for x in x0..=x1 {
                canvas.put_pixel(x as u32, y as u32, INK);
            }
        }
    }

    fn fill_ellipse(canvas: &mut RgbaImage, cx: f32, cy: f32, rx: f32, ry: f32) {
        for (x, y, pixel) in canvas.enumerate_pixels_mut() {
            let dx = (x as f32 - cx) / rx;
            let dy = (y as f32 - cy) / ry;
            if dx * dx + dy * dy <= 1.0 {
                *pixel = INK;
            }
        }
    }

    fn clear_ellipse(canvas: &mut RgbaImage, cx: f32, cy: f32, rx: f32, ry: f32) {
        for (x, y, pixel) in canvas.enumerate_pixels_mut() {
            let dx = (x as f32 - cx) / rx;
            let dy = (y as f32 - cy) / ry;
            if dx * dx + dy * dy <= 1.0 {
                *pixel = PAPER;
            }
        }
    }

    /// Five staff lines every 8 rows (space = 8) across the canvas.
    fn staff_lines(canvas: &mut RgbaImage) {
        for y in [10, 18, 26, 34, 42] {
            fill_rect(canvas, 0, y, 239, y);
        }
    }

    #[test]
    fn extraction_isolates_heads_from_lines_beams_and_stems() {
        // A real band's ink mix: filled head with an up-stem on a
        // staff line, hollow head on a lower line, a beam, a
        // barline, and a staccato dot. Everything except the two
        // heads is line ink or sub-notehead speck — the object map
        // must hold exactly the heads, with head-scale bounds.
        let mut canvas = RgbaImage::from_pixel(240, 60, PAPER);
        staff_lines(&mut canvas);
        fill_ellipse(&mut canvas, 50.0, 18.0, 4.0, 3.0);
        fill_rect(&mut canvas, 54, 4, 54, 15); // up-stem through the head
        fill_ellipse(&mut canvas, 120.0, 34.0, 4.0, 3.0);
        clear_ellipse(&mut canvas, 120.0, 34.0, 2.0, 1.0);
        fill_rect(&mut canvas, 100, 6, 160, 8); // beam
        fill_rect(&mut canvas, 200, 2, 200, 50); // barline
        fill_ellipse(&mut canvas, 80.0, 10.0, 1.2, 1.2); // staccato dot

        let objects = extract_objects(&canvas, 0, 0, 240, 60, 8.0);
        assert_eq!(objects.len(), 2, "exactly the two heads: {objects:?}");

        let filled = &objects[0];
        assert!(
            filled.centroid().0 < 60.0 && (filled.centroid().1 - 18.0).abs() < 3.0,
            "filled head near (50,18): {filled:?}"
        );
        assert!(
            filled.width() <= 10.0 && filled.height() <= 8.0,
            "filled head stays head-scale: {filled:?}"
        );

        let hollow = &objects[1];
        assert!(
            hollow.centroid().0 > 100.0 && (hollow.centroid().1 - 34.0).abs() < 3.0,
            "hollow head near (120,34): {hollow:?}"
        );
        // The ring must not include its own hole: the centre the
        // line erased stays out of the pixel list.
        assert!(
            !hollow.pixels.contains(&(120, 34)),
            "ring centre must stay hollow: {hollow:?}"
        );
    }

    #[test]
    fn objects_carry_exact_pixels() {
        // The recolor contract: an object's pixel list is exactly the
        // dark pixels inside its bounds — recoloring the list paints
        // the whole symbol, never past it.
        let mut canvas = RgbaImage::from_pixel(60, 40, PAPER);
        fill_ellipse(&mut canvas, 30.0, 20.0, 5.0, 3.5);
        let objects = extract_objects(&canvas, 0, 0, 60, 40, 8.0);
        assert_eq!(objects.len(), 1);
        let object = &objects[0];
        let mut dark = 0_usize;
        for y in object.y0..=object.y1 {
            for x in object.x0..=object.x1 {
                let pixel = canvas.get_pixel(x as u32, y as u32);
                if (i32::from(pixel[0]) + i32::from(pixel[1]) + i32::from(pixel[2])) / 3
                    < INK_AVERAGE
                {
                    dark += 1;
                    assert!(
                        object.pixels.contains(&(x, y)),
                        "dark pixel ({x},{y}) missing from the object"
                    );
                }
            }
        }
        assert_eq!(object.pixels.len(), dark, "object pixels == dark pixels");
        let (cx, cy) = object.centroid();
        assert!((cx - 30.0).abs() < 1.0 && (cy - 20.0).abs() < 1.0);
    }

    #[test]
    fn band_offset_lands_objects_in_canvas_coordinates() {
        // Extraction runs per band on a shared canvas: coordinates
        // must come back in canvas space, not band-local.
        let mut canvas = RgbaImage::from_pixel(100, 40, PAPER);
        fill_ellipse(&mut canvas, 70.0, 20.0, 5.0, 3.5);
        let objects = extract_objects(&canvas, 40, 0, 60, 40, 8.0);
        assert_eq!(objects.len(), 1);
        let (cx, cy) = objects[0].centroid();
        assert!((cx - 70.0).abs() < 1.5, "centroid x {cx} in canvas space");
        assert!((cy - 20.0).abs() < 1.0);
    }
}
