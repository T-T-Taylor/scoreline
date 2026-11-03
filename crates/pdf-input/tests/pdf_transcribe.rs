//! Integration tests against the real fixture in `testdata/`.
//!
//! Both external dependencies are runtime-optional and the tests skip
//! cleanly when absent:
//!
//! * pdfium — `SCORELINE_PDFIUM_LIB` (absolute path, since test binaries
//!   run with the package dir as CWD) or the system loader path. The dev
//!   machine keeps a copy in `testdata/lib/libpdfium.so`, extracted from
//!   the `pypdfium2` wheel.
//! * oemer — the `oemer` command on `PATH` (`pip install oemer`). The
//!   full transcribe test takes minutes (model download + inference), so
//!   it is `#[ignore]`d; run it explicitly:
//!   `cargo test -p scoreline-pdf-input -- --ignored`.

use std::path::{Path, PathBuf};

use scoreline_pdf_input::{TranscribeOptions, omr, pdf, pdf_to_notes};

/// Anchors the gitignored fixture at the workspace root — cargo runs
/// test binaries with the *package* dir as CWD.
fn medley_path() -> Option<PathBuf> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("manifest dir sits two levels under the workspace root");
    let medley = root.join("testdata/stars-were-gleaming-christmas-medley.pdf");
    if medley.exists() {
        Some(medley)
    } else {
        eprintln!(
            "skipping: {} not present (gitignored test fixture)",
            medley.display()
        );
        None
    }
}

fn pdfium_available() -> bool {
    let Some(medley) = medley_path() else {
        return false;
    };
    let scratch =
        std::env::temp_dir().join(format!("scoreline-pdfium-probe-{}", std::process::id()));
    std::fs::create_dir_all(&scratch).expect("scratch dir");
    let ok = pdf::render_pages(&medley, 72, &scratch).is_ok();
    let _ = std::fs::remove_dir_all(&scratch);
    ok
}

#[test]
fn medley_pages_render_to_sized_pngs() {
    let Some(medley) = medley_path() else {
        return;
    };

    let scratch =
        std::env::temp_dir().join(format!("scoreline-pdf-test-{}", std::process::id()));
    std::fs::create_dir_all(&scratch).expect("scratch dir");

    let images = pdf::render_pages(&medley, 300, &scratch);
    let images = match images {
        Ok(images) => images,
        Err(scoreline_pdf_input::PdfInputError::PdfiumUnavailable(reason)) => {
            eprintln!("skipping: pdfium unavailable ({reason})");
            let _ = std::fs::remove_dir_all(&scratch);
            return;
        }
        Err(error) => panic!("render failed: {error}"),
    };

    assert_eq!(images.len(), 3, "the medley has three pages");
    for (page, path) in images.iter().enumerate() {
        let bytes = std::fs::read(path).unwrap_or_default();
        assert!(bytes.len() > 50_000, "page {} rendered empty", page + 1);
        // PNG magic.
        assert_eq!(&bytes[..4], b"\x89PNG", "page {} is a PNG", page + 1);
    }

    let _ = std::fs::remove_dir_all(&scratch);
}

#[test]
fn missing_pdfium_is_a_precise_error() {
    // Without SCORELINE_PDFIUM_LIB set and no system pdfium, the error
    // names the missing library rather than something generic.
    if std::env::var_os("SCORELINE_PDFIUM_LIB").is_some() {
        eprintln!("skipping: SCORELINE_PDFIUM_LIB is set on this machine");
        return;
    }
    // Only meaningful when the system really lacks pdfium; otherwise it
    // would spuriously fail, so probe cheaply first.
    if pdfium_available() {
        eprintln!("skipping: a pdfium library is loadable");
        return;
    }
    let scratch = std::env::temp_dir().join("scoreline-pdfium-probe");
    std::fs::create_dir_all(&scratch).expect("scratch");
    let error = pdf::render_pages(Path::new("no-such.pdf"), 72, &scratch)
        .expect_err("no library, no render");
    assert!(matches!(
        error,
        scoreline_pdf_input::PdfInputError::PdfiumUnavailable(_)
    ));
    let _ = std::fs::remove_dir_all(&scratch);
}

/// The real end-to-end: the medley PDF → notes. Minutes of OMR inference
/// per page, so opt in with `--ignored`.
#[test]
#[ignore = "runs oemer for minutes per page; run explicitly with --ignored"]
fn medley_transcribes_end_to_end() {
    let Some(medley) = medley_path() else {
        return;
    };
    if !omr::oemer_available() {
        eprintln!("skipping: oemer not installed (pip install oemer)");
        return;
    }

    let notes = pdf_to_notes(&medley, &TranscribeOptions::default()).expect("transcribes");
    assert!(!notes.is_empty(), "a medley transcribes to some notes");
    assert!(
        notes
            .windows(2)
            .all(|pair| pair[0].start_time <= pair[1].start_time),
        "notes come out sorted"
    );
    assert!(
        notes.iter().all(|note| note.pitch <= 108),
        "piano-range pitches"
    );
    let span = notes
        .iter()
        .map(|note| note.end_time)
        .fold(0.0_f64, f64::max);
    // The medley backs "Winter 1.mp4" (~204 s). OMR timing is approximate
    // but the page-merge should land in the same ballpark.
    assert!(
        (120.0..=300.0).contains(&span),
        "transcribed span {span:.1}s is in the performance's ballpark"
    );
    println!("transcribed {} notes over {span:.1}s", notes.len());
}

/// A full cache hit must serve the stored MusicXML without touching
/// oemer. Proven by pre-seeding every page with a synthetic XML whose
/// notes no OMR run would produce (a lone C4 per page) and checking the
/// merged output comes back exactly — which also makes this the one
/// end-to-end test that passes on machines *without* oemer installed.
#[test]
fn cached_omr_results_skip_transcription() {
    let Some(medley) = medley_path() else {
        return;
    };
    // pdfium is still needed to open and render the document.
    let probe = std::env::temp_dir().join(format!("scoreline-omr-hit-probe-{}", std::process::id()));
    std::fs::create_dir_all(&probe).expect("probe scratch");
    if pdf::render_pages(&medley, 72, &probe).is_err() {
        eprintln!("skipping: pdfium unavailable");
        let _ = std::fs::remove_dir_all(&probe);
        return;
    }
    let _ = std::fs::remove_dir_all(&probe);

    let cache = std::env::temp_dir().join(format!("scoreline-omr-hit-{}", std::process::id()));
    let key_dir = cache.join(scoreline_pdf_input::cache_key(&medley, 300));
    std::fs::create_dir_all(&key_dir).expect("cache key dir");
    for page in 1..=3 {
        std::fs::write(
            key_dir.join(format!("page-{page:03}.xml")),
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
             <score-partwise version=\"4.0\"><part-list>\
             <score-part id=\"P1\"><part-name>Piano</part-name></score-part>\
             </part-list><part id=\"P1\"><measure number=\"1\">\
             <attributes><divisions>4</divisions></attributes>\
             <note><pitch><step>C</step><octave>4</octave></pitch>\
             <duration>4</duration><type>quarter</type></note>\
             <note><pitch><step>C</step><octave>4</octave></pitch>\
             <duration>4</duration><type>quarter</type></note>\
             </measure></part></score-partwise>",
        )
        .expect("seeds cache");
    }

    let options = TranscribeOptions {
        cache_dir: Some(cache.clone()),
        ..TranscribeOptions::default()
    };
    let notes = pdf_to_notes(&medley, &options).expect("cache-served transcription");

    let _ = std::fs::remove_dir_all(&cache);

    assert_eq!(notes.len(), 6, "two seeded notes per page, three pages");
    let starts: Vec<f64> = notes.iter().map(|note| note.start_time).collect();
    assert_eq!(starts, vec![0.0, 0.5, 1.0, 1.5, 2.0, 2.5], "pages merge sequentially");
    assert!(
        notes.iter().all(|note| note.pitch == 60),
        "every note is the seeded C4 — oemer never ran"
    );
}
