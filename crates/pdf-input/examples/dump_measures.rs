//! Temp diagnostic: parse one oemer MusicXML page and print the
//! measure grid — per measure: parsed start, duration, note count,
//! and a flag for non-monotone starts or notes starting before the
//! measure does. Exposes where the walk/repair breaks bar continuity
//! on real oemer output.

use scoreline_pdf_input::musicxml::parse_musicxml;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::args().nth(1).ok_or("usage: dump_measures <xml>")?;
    let xml = std::fs::read_to_string(&path)?;
    let parsed = parse_musicxml(&xml)?;

    println!(
        "notes {} | measures {} | staves {}",
        parsed.notes.len(),
        parsed.measures.len(),
        parsed.staves
    );
    let mut prev_end = 0.0_f64;
    for m in &parsed.measures {
        let count = parsed
            .sheet
            .iter()
            .filter(|meta| meta.measure == m.measure)
            .count();
        let flag = if m.start_time < prev_end - 1e-9 {
            "   <-- starts before previous measure ends"
        } else {
            ""
        };
        println!(
            "  m{:2} start {:8.3} dur {:6.3} notes {:2}{}",
            m.measure, m.start_time, m.duration, count, flag
        );
        prev_end = m.start_time + m.duration;
    }

    // Notes whose score time falls outside their measure's span.
    println!("\nnotes outside their measure span:");
    for (note, meta) in parsed.notes.iter().zip(&parsed.sheet) {
        if let Some(m) = parsed
            .measures
            .iter()
            .find(|m| m.measure == meta.measure)
        {
            if note.start_time < m.start_time - 1e-9
                || note.start_time > m.start_time + m.duration + 1e-9
            {
                println!(
                    "  m{:2} note start {:8.3} span {:8.3}..{:.3} pitch {}",
                    meta.measure, note.start_time, m.start_time, m.start_time + m.duration,
                    note.pitch
                );
            }
        }
    }
    Ok(())
}
