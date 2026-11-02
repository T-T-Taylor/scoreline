//! The oemer OMR subprocess: one page image → one MusicXML file.
//!
//! `oemer` is a Python command-line tool (`pip install oemer`). It is a
//! runtime-optional dependency: machines without it get
//! [`PdfInputError::OmerUnavailable`] and the tests skip, the same way GPU
//! tests skip without an adapter.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::PdfInputError;

/// The oemer executable name per platform (pip installs a console script).
#[cfg(windows)]
const OMER: &str = "oemer.exe";
#[cfg(not(windows))]
const OMER: &str = "oemer";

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

    let output = command.output().map_err(|error| {
        PdfInputError::OmerUnavailable(format!("can't run `{OMER}`: {error}"))
    })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let tail = stderr
            .lines()
            .next_back()
            .unwrap_or("no stderr output")
            .to_string();
        return Err(PdfInputError::OmerFailed { page, message: tail });
    }

    let mut xmls: Vec<PathBuf> = std::fs::read_dir(&out_dir)
        .map_err(|error| PdfInputError::OmerFailed {
            page,
            message: format!("can't list output dir: {error}"),
        })?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| {
            path.extension()
                .is_some_and(|ext| {
                    ext.eq_ignore_ascii_case("xml") || ext.eq_ignore_ascii_case("musicxml")
                })
        })
        .collect();
    xmls.sort();
    xmls.into_iter()
        .next()
        .ok_or(PdfInputError::OmerNoOutput { page })
}
