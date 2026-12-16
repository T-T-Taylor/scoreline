//! The oemer OMR subprocess: one page image → one MusicXML file.
//!
//! `oemer` is a Python command-line tool (`pip install oemer`). It is a
//! runtime-optional dependency: machines without it get
//! [`PdfInputError::OmerUnavailable`] and the tests skip, the same way GPU
//! tests skip without an adapter.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::PdfInputError;

/// The oemer executable name per platform (pip installs a console script).
#[cfg(windows)]
const OMER: &str = "oemer.exe";
#[cfg(not(windows))]
const OMER: &str = "oemer";

/// The Audiveris launcher name per platform (the installer's bundle).
#[cfg(windows)]
const AUDIVERIS: &str = "Audiveris.exe";
#[cfg(not(windows))]
const AUDIVERIS: &str = "audiveris";

/// Whether an Audiveris launcher is configured (`AUDIVERIS_BIN`) or
/// found on `PATH`. Used to pick the stronger OMR engine by default.
pub fn audiveris_available() -> bool {
    if let Some(configured) = std::env::var_os("AUDIVERIS_BIN") {
        if Path::new(&configured).is_file() {
            return true;
        }
    }
    let Some(paths) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&paths)
        .map(|dir| dir.join(AUDIVERIS))
        .any(|candidate| candidate.is_file())
}

/// Whether the `oemer` command can be found on `PATH`.
pub fn oemer_available() -> bool {
    find_oemer().is_some()
}

fn find_oemer() -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    std::env::split_paths(&paths)
        .map(|dir| dir.join(OMER))
        .find(|candidate| candidate.is_file())
}

/// Transcribes one page image into MusicXML by running
/// `oemer <image> -o <dir>` (plus `-d`, oemer's without-deskew flag, for
/// the straight pdfium renders we feed it), returning the MusicXML path.
///
/// With `deskew = true` the `-d` flag is omitted so oemer straightens
/// skewed photos first. oemer also writes a debug analysis image next to
/// the MusicXML; that one is ignored.
pub fn transcribe_page(
    image: &Path,
    page: usize,
    scratch: &Path,
    deskew: bool,
) -> Result<PathBuf, PdfInputError> {
    let program = find_oemer().ok_or_else(|| {
        PdfInputError::OmerUnavailable(format!(
            "no `{OMER}` on PATH — install with `pip install oemer`"
        ))
    })?;

    let out_dir = scratch.join(format!("omr-page-{}", page + 1));
    std::fs::create_dir_all(&out_dir).map_err(|error| PdfInputError::OmerFailed {
        page,
        message: format!("can't create output dir: {error}"),
    })?;

    let mut command = Command::new(program);
    command.arg(image).arg("-o").arg(&out_dir);
    if !deskew {
        command.arg("-d");
    }

    let output = command
        .output()
        .map_err(|error| PdfInputError::OmerUnavailable(format!("can't run `{OMER}`: {error}")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        // Keep the last few lines: oemer's failure is usually a short
        // Python traceback, and the final line alone ("ValueError:
        // max() arg is an empty sequence") names the exception but not
        // the module that raised it.
        let tail = stderr
            .lines()
            .rev()
            .take(12)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join(" | ");
        let tail = if tail.is_empty() {
            "no stderr output".to_string()
        } else {
            tail
        };
        return Err(PdfInputError::OmerFailed {
            page,
            message: tail,
        });
    }

    let mut xmls: Vec<PathBuf> = std::fs::read_dir(&out_dir)
        .map_err(|error| PdfInputError::OmerFailed {
            page,
            message: format!("can't list output dir: {error}"),
        })?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| {
            path.extension().is_some_and(|ext| {
                ext.eq_ignore_ascii_case("xml") || ext.eq_ignore_ascii_case("musicxml")
            })
        })
        .collect();
    xmls.sort();
    xmls.into_iter()
        .next()
        .ok_or(PdfInputError::OmerNoOutput { page })
}

/// A valid MusicXML document with one empty part and no measures —
/// what a non-music page contributes to the merged score.
const EMPTY_PAGE_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE score-partwise PUBLIC "-//Recordare//DTD MusicXML 4.0 Partwise//EN" "http://www.musicxml.org/dtds/partwise.dtd">
<score-partwise version="4.0">
  <part-list>
    <score-part id="P1"><part-name>Music</part-name></score-part>
  </part-list>
  <part id="P1"></part>
</score-partwise>
"#;

/// Transcribes one page image with Audiveris:
/// `Audiveris -batch -export -output <dir> <image>`.
///
/// Audiveris exports a compressed MusicXML (`.mxl`, a ZIP holding the
/// score XML). We unpack the score entry to `page-NNN.xml` so the rest
/// of the pipeline sees a plain MusicXML file, exactly as it does for
/// oemer. Audiveris is a desktop app, but `-batch` runs headless; the
/// bundled launcher carries its own Java runtime.
pub fn transcribe_page_audiveris(
    image: &Path,
    page: usize,
    scratch: &Path,
    program: &Path,
) -> Result<PathBuf, PdfInputError> {
    let out_dir = scratch.join(format!("audiveris-page-{}", page + 1));
    std::fs::create_dir_all(&out_dir).map_err(|error| PdfInputError::OmerFailed {
        page,
        message: format!("can't create Audiveris output dir: {error}"),
    })?;

    let output = Command::new(program)
        .arg("-batch")
        .arg("-export")
        .arg("-output")
        .arg(&out_dir)
        .arg(image)
        .output()
        .map_err(|error| {
            PdfInputError::OmerUnavailable(format!(
                "can't run Audiveris at {}: {error}",
                program.display()
            ))
        })?;
    if !output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        // Front matter (covers, contents, prose) has no staves, and
        // Audiveris reports that as a failed scale step. A book's
        // non-music pages are not a transcription failure: cache an
        // empty score for the page and keep going. Any other failure
        // still aborts — silently dropping a music page would lose
        // notes and measures.
        if stdout.contains("No regularly spaced lines found") {
            let xml_path = scratch.join(format!("audiveris-page-{}-empty.xml", page + 1));
            std::fs::write(&xml_path, EMPTY_PAGE_XML).map_err(|error| {
                PdfInputError::OmerFailed {
                    page,
                    message: format!("can't write the empty-page transcript: {error}"),
                }
            })?;
            return Ok(xml_path);
        }
        let tail = stderr
            .lines()
            .rev()
            .find(|line| !line.trim().is_empty())
            .or_else(|| stdout.lines().rev().find(|line| !line.trim().is_empty()))
            .unwrap_or("no output");
        return Err(PdfInputError::OmerFailed {
            page,
            message: format!("Audiveris: {tail}"),
        });
    }

    let mut archives: Vec<PathBuf> = std::fs::read_dir(&out_dir)
        .map_err(|error| PdfInputError::OmerFailed {
            page,
            message: format!("can't list Audiveris output dir: {error}"),
        })?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| {
            path.extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("mxl"))
        })
        .collect();
    archives.sort();
    let archive = archives
        .first()
        .ok_or(PdfInputError::OmerNoOutput { page })?;

    let xml = read_score_xml(archive).map_err(|message| PdfInputError::OmerFailed {
        page,
        message: format!("can't unpack Audiveris MusicXML: {message}"),
    })?;
    let xml_path = out_dir.join(format!("page-{:03}.xml", page + 1));
    std::fs::write(&xml_path, xml).map_err(|error| PdfInputError::OmerFailed {
        page,
        message: format!("can't write unpacked Audiveris MusicXML: {error}"),
    })?;
    Ok(xml_path)
}

/// Reads the score XML out of an Audiveris `.mxl` archive. The archive
/// also holds `META-INF/container.xml`; the score entry is the largest
/// XML member (container is a few hundred bytes).
fn read_score_xml(archive: &Path) -> Result<String, String> {
    let file = std::fs::File::open(archive).map_err(|error| error.to_string())?;
    let mut zip = zip::ZipArchive::new(file).map_err(|error| error.to_string())?;
    let mut best: Option<(usize, String)> = None;
    for index in 0..zip.len() {
        let mut entry = zip.by_index(index).map_err(|error| error.to_string())?;
        if entry.is_dir() {
            continue;
        }
        let name = entry.name().to_string();
        if name.eq_ignore_ascii_case("META-INF/container.xml") {
            continue;
        }
        if !(name.ends_with(".xml") || name.ends_with(".musicxml")) {
            continue;
        }
        let mut xml = String::new();
        if entry.read_to_string(&mut xml).is_err() {
            continue;
        }
        if best.as_ref().is_none_or(|(size, _)| xml.len() > *size) {
            best = Some((xml.len(), xml));
        }
    }
    best.map(|(_, xml)| xml)
        .ok_or_else(|| "no score XML in the archive".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn the_empty_page_transcript_parses_to_nothing() {
        let parsed = crate::musicxml::parse_musicxml(EMPTY_PAGE_XML).expect("empty page parses");
        assert!(parsed.notes.is_empty());
        assert!(parsed.sheet.is_empty());
        assert!(parsed.measures.is_empty());
    }

    #[test]
    fn the_score_xml_is_unpacked_from_an_mxl() {
        // Audiveris exports a ZIP whose container entry is tiny and
        // whose score entry is the real MusicXML; the reader must pick
        // the score, not the container.
        let path = std::env::temp_dir().join(format!(
            "scoreline-mxl-{}-{:?}.mxl",
            std::process::id(),
            std::thread::current().id()
        ));
        {
            let file = std::fs::File::create(&path).expect("creates mxl");
            let mut zip = zip::ZipWriter::new(file);
            let options = zip::write::SimpleFileOptions::default();
            zip.start_file("META-INF/container.xml", options)
                .expect("container entry");
            zip.write_all(b"<container/>").expect("writes container");
            zip.start_file("score.xml", options).expect("score entry");
            zip.write_all(b"<score-partwise version=\"4.0\"><part id=\"P1\"/></score-partwise>")
                .expect("writes score");
            zip.finish().expect("finishes archive");
        }

        let xml = read_score_xml(&path).expect("reads score entry");
        assert!(xml.contains("score-partwise"));
        assert!(!xml.contains("container"), "container is skipped");

        let _ = std::fs::remove_file(&path);
    }
}
