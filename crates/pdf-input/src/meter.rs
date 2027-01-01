//! Printed time signatures read from a born-digital PDF's text layer.
//!
//! OMR occasionally misreads a meter's digits (a printed 9/8 becoming
//! 6/8), misses a printed change entirely (reading the glyphs as a
//! note), and then bounds every timing repair on the page with the
//! wrong bar length. The PDF's own text layer still carries the printed
//! meter digits, so we group the stacked digits per staff system and
//! hand each change's length and page x extent to the MusicXML parser,
//! which locates the measure it opens and restores the printed clock.

use crate::pdf::{is_notation_font, PageGlyph};

/// One printed time signature on a page: its bar length in quarter
/// notes and its horizontal ink extent in page pixels. The x extent
/// pairs the printed change with the written measure whose column it
/// starts (OMR sometimes misses a meter change, or reads the digits
/// as a note).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct PrintedMeter {
    pub bar_q: f64,
    pub x0: f32,
    pub x1: f32,
}

/// Extracts each system's printed meter changes, left to right, with
/// their page x extent. Returns one (possibly empty) list per system
/// band; systems without a printed meter change stay empty.
pub(crate) fn printed_meters(
    glyphs: &[PageGlyph],
    system_bands: &[(f32, f32)],
) -> Vec<Vec<PrintedMeter>> {
    let mut per_system: Vec<Vec<&PageGlyph>> = vec![Vec::new(); system_bands.len()];
    for glyph in glyphs {
        if !is_notation_font(&glyph.font)
            || !glyph.symbol.is_ascii_digit()
            || glyph.right <= glyph.left
            || glyph.bottom <= glyph.top
        {
            continue;
        }
        let centre_y = (glyph.top + glyph.bottom) * 0.5;
        let Some(index) = system_bands
            .iter()
            .position(|&(top, bottom)| centre_y >= top && centre_y <= bottom)
        else {
            continue;
        };
        per_system[index].push(glyph);
    }
    per_system
        .iter()
        .map(|digits| meters_on_system(digits))
        .collect()
}

struct Digit<'a> {
    glyph: &'a PageGlyph,
    x0: f32,
    x1: f32,
    y0: f32,
    y1: f32,
    height: f32,
}

impl Digit<'_> {
    fn centre_y(&self) -> f32 {
        (self.y0 + self.y1) * 0.5
    }
}

struct Row {
    text: String,
    x0: f32,
    x1: f32,
    centre_y: f32,
    height: f32,
}

struct Meter {
    bar_q: f64,
    x0: f32,
    x1: f32,
}

fn meters_on_system(glyphs: &[&PageGlyph]) -> Vec<PrintedMeter> {
    let digits: Vec<Digit<'_>> = glyphs
        .iter()
        .map(|glyph| Digit {
            glyph,
            x0: glyph.left,
            x1: glyph.right,
            y0: glyph.top,
            y1: glyph.bottom,
            height: (glyph.bottom - glyph.top).max(1.0),
        })
        .collect();
    if digits.is_empty() {
        return Vec::new();
    }
    // Group digits into horizontal columns: a stacked meter's digits
    // share a column, including multi-digit beats printed side by side.
    let mut columns: Vec<Vec<&Digit<'_>>> = Vec::new();
    let mut ordered: Vec<&Digit<'_>> = digits.iter().collect();
    ordered.sort_by(|a, b| a.x0.partial_cmp(&b.x0).unwrap_or(std::cmp::Ordering::Equal));
    for digit in ordered {
        let joins_last = columns.last().is_some_and(|column| {
            let right = column
                .iter()
                .map(|d| d.x1)
                .fold(f32::NEG_INFINITY, f32::max);
            let height = column
                .iter()
                .map(|d| d.height)
                .fold(0.0_f32, f32::max)
                .max(digit.height);
            digit.x0 <= right + height
        });
        if joins_last {
            columns.last_mut().expect("checked above").push(digit);
        } else {
            columns.push(vec![digit]);
        }
    }

    let mut meters: Vec<Meter> = Vec::new();
    for mut column in columns {
        column.sort_by(|a, b| {
            a.centre_y()
                .partial_cmp(&b.centre_y())
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let mut rows: Vec<Row> = Vec::new();
        for digit in column {
            let joins_row = rows.last().is_some_and(|row| {
                (row.centre_y - digit.centre_y()).abs() <= 0.75 * row.height.max(digit.height)
            });
            if joins_row {
                let row = rows.last_mut().expect("checked above");
                row.text.push(digit.glyph.symbol);
                row.x0 = row.x0.min(digit.x0);
                row.x1 = row.x1.max(digit.x1);
                row.height = row.height.max(digit.height);
            } else {
                rows.push(Row {
                    text: digit.glyph.symbol.to_string(),
                    x0: digit.x0,
                    x1: digit.x1,
                    centre_y: digit.centre_y(),
                    height: digit.height,
                });
            }
        }
        // Split the column's rows into separate staves: the top and
        // bottom digits of one meter sit about two digit-heights apart,
        // while the next staff's copy is many heights away.
        let mut stacks: Vec<Vec<Row>> = Vec::new();
        for row in rows {
            let starts_stack = stacks
                .last()
                .and_then(|stack| stack.last())
                .is_some_and(|last| {
                    row.centre_y - last.centre_y > 3.0 * last.height.max(row.height)
                });
            if starts_stack || stacks.is_empty() {
                stacks.push(vec![row]);
            } else {
                stacks.last_mut().expect("checked above").push(row);
            }
        }
        for stack in stacks {
            if stack.len() != 2 {
                continue;
            }
            let Some(beats) = stack[0].text.parse::<f64>().ok() else {
                continue;
            };
            let Some(beat_type) = stack[1].text.parse::<f64>().ok() else {
                continue;
            };
            if beats <= 0.0 || beat_type <= 0.0 {
                continue;
            }
            let x0 = stack[0].x0.min(stack[1].x0);
            let x1 = stack[0].x1.max(stack[1].x1);
            meters.push(Meter {
                bar_q: beats * 4.0 / beat_type,
                x0,
                x1,
            });
        }
    }

    // The same meter is printed on both staves of a grand staff: keep
    // one candidate per x column.
    meters.sort_by(|a, b| a.x0.partial_cmp(&b.x0).unwrap_or(std::cmp::Ordering::Equal));
    let mut unique: Vec<Meter> = Vec::new();
    for meter in meters {
        let duplicate = unique.last().is_some_and(|last| {
            meter.x0 <= last.x1 && last.x0 <= meter.x1 && (meter.bar_q - last.bar_q).abs() < 1e-6
        });
        if !duplicate {
            unique.push(meter);
        }
    }
    unique
        .into_iter()
        .map(|meter| PrintedMeter {
            bar_q: meter.bar_q,
            x0: meter.x0,
            x1: meter.x1,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn digit(symbol: char, x: f32, y: f32) -> PageGlyph {
        PageGlyph {
            x,
            y,
            left: x - 4.0,
            right: x + 4.0,
            top: y - 3.0,
            bottom: y + 3.0,
            font: "AAAAAB+Maestro".to_string(),
            symbol,
        }
    }

    #[test]
    fn reads_stacked_meter_digits_once_per_system() {
        // 9/8 printed on both the treble and bass staves of one system,
        // then a 3/4 change later on the same system.
        let glyphs = vec![
            digit('9', 100.0, 90.0),
            digit('8', 100.0, 103.0),
            digit('9', 100.0, 190.0),
            digit('8', 100.0, 203.0),
            digit('3', 300.0, 90.0),
            digit('4', 300.0, 103.0),
            digit('3', 300.0, 190.0),
            digit('4', 300.0, 203.0),
            // A lone tuplet digit is not a meter.
            digit('3', 400.0, 96.0),
        ];
        let meters = printed_meters(&glyphs, &[(60.0, 230.0)]);
        let bars: Vec<Vec<f64>> = meters
            .into_iter()
            .map(|system| system.into_iter().map(|meter| meter.bar_q).collect())
            .collect();
        assert_eq!(bars, vec![vec![4.5, 3.0]]);
    }

    #[test]
    fn ignores_non_notation_fonts_and_empty_systems() {
        let mut text = digit('9', 100.0, 90.0);
        text.font = "TimesNewRomanPSMT".to_string();
        let glyphs = vec![text, digit('8', 100.0, 103.0)];
        let meters = printed_meters(&glyphs, &[(60.0, 230.0), (300.0, 450.0)]);
        assert!(meters.iter().all(Vec::is_empty));
    }
}
