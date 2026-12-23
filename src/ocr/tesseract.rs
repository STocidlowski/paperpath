//! The `tesseract` program, run a page at a time.
//!
//! ```text
//! tesseract stdin stdout -l eng --psm 3 tsv
//! ```
//!
//! The page goes in on standard input as an uncompressed BMP, which
//! Tesseract's image library reads without any other library's help, and the
//! words come back on standard output as tab-separated rows. **Nothing is
//! written to a disk**: there is no temporary file to remove or to leave
//! behind, which matters because the page may be somebody's. `--psm 3` is
//! Tesseract's default, "fully automatic page segmentation, but no OSD": it
//! finds the blocks and lines itself and does not try to tell which way up
//! the page is (that needs a data file, `osd`, which is often not installed;
//! this module's own check does not).
//!
//! The rows are `level page_num block_num par_num line_num word_num left top
//! width height conf text`. Level 5 is a word; its rectangle is in the
//! image's pixels and its `conf` is 0 to 100. Every other level is a block,
//! paragraph or line with `conf` -1 and no text, and is passed over.
//!
//! Tesseract's messages (standard error) name files, languages and
//! settings, never what it read, so the first of them is safe to show. Its
//! standard output is the page's words and is never logged or put in an
//! error.

use std::{
    io::{
        ErrorKind,
        Write as _,
    },
    process::{
        Command,
        Output,
        Stdio,
    },
    thread,
    time::Duration,
};

use image::{
    ExtendedColorType,
    GrayImage,
    codecs::bmp::BmpEncoder,
};

use super::{
    OcrError,
    Reading,
    Word,
    fit,
};
use crate::sane::{
    ChildEnded,
    wait_bounded,
};

/// The program, looked for on `PATH`.
pub(super) const TESSERACT: &str = "tesseract";

/// The language asked for when the caller names none.
const DEFAULT_LANGUAGE: &str = "eng";

/// How long listing the languages may take: it reads a directory.
const LIST_TIMEOUT: Duration = Duration::from_secs(10);

/// The longest side Tesseract takes: its image sizes are 16-bit.
const MAX_SIDE: u32 = 32_767;

/// Run `program` with `args`, `input` on its standard input, for at most
/// `timeout`.
fn run(program: &str, args: &[&str], input: Vec<u8>, timeout: Duration) -> Result<Output, OcrError> {
    // As in the scanner backend: no unit test runs the real program on
    // whatever machine `cargo test` is on. A test drives a stub.
    #[cfg(test)]
    assert_ne!(program, TESSERACT, "a unit test must not run the real `{TESSERACT}`");

    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| {
            if error.kind() == ErrorKind::NotFound {
                OcrError::EngineMissing {
                    detail: format!("there is no `{program}` program"),
                }
            } else {
                OcrError::Failed {
                    detail: format!("`{program}` could not be started: {error}"),
                }
            }
        })?;
    // Written from a thread of its own: a page is larger than a pipe holds,
    // and the program may write before it has read it all. A write that
    // fails is a program that has gone, which its exit status reports.
    // Dropping the pipe is what tells the program the page is whole.
    if let Some(mut stdin) = child.stdin.take() {
        thread::spawn(move || drop(stdin.write_all(&input)));
    }
    wait_bounded(child, program, timeout).map_err(|ended| match ended {
        ChildEnded::Unwaitable { detail } => OcrError::Failed {
            detail: format!("`{program}` could not be waited for: {detail}"),
        },
        ChildEnded::TimedOut => OcrError::TimedOut {
            seconds: timeout.as_secs(),
        },
    })
}

/// What a failed run is reported as: [`OcrError::NoLanguage`] when
/// Tesseract says it could not load the language, and otherwise its first
/// message.
fn failure(program: &str, stderr: &[u8], language: Option<&str>) -> OcrError {
    let stderr = String::from_utf8_lossy(stderr);
    if stderr.contains("Failed loading language") || stderr.contains("couldn't load any languages") {
        return OcrError::NoLanguage {
            wanted: language.map(str::to_owned),
        };
    }
    let said = stderr.lines().map(str::trim).find(|line| !line.is_empty()).unwrap_or("it gave no reason");
    OcrError::Failed {
        detail: format!("`{program}`: {said}"),
    }
}

/// The languages `program` has data for, as it names them (`eng`, `deu`).
///
/// `osd` is in Tesseract's list and is not a language: it is the data for
/// telling a page's script and which way up it is.
pub(super) fn languages(program: &str) -> Result<Vec<String>, OcrError> {
    let output = run(program, &["--list-langs"], Vec::new(), LIST_TIMEOUT)?;
    if !output.status.success() {
        return Err(failure(program, &output.stderr, None));
    }
    // Tesseract 3 and 4.0 print the list on standard error, later ones on
    // standard output.
    let listed = if output.stdout.iter().all(u8::is_ascii_whitespace) { &output.stderr } else { &output.stdout };
    Ok(parse_languages(&String::from_utf8_lossy(listed)))
}

/// The names in `--list-langs` output: every line after the heading
/// ("List of available languages in … (7):") but `osd`.
fn parse_languages(listing: &str) -> Vec<String> {
    listing
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.contains(' ') && *line != "osd")
        .map(str::to_owned)
        .collect()
}

/// Read `image` as it lies, in `language` or in the default one.
///
/// With no language asked for, `eng` is tried; a Tesseract without it is
/// asked what it has and the first of those is used.
pub(super) fn read(program: &str, image: &GrayImage, language: Option<&str>, timeout: Duration) -> Result<Reading, OcrError> {
    let (given, back) = fit(image, MAX_SIDE);
    let mut page = Vec::new();
    BmpEncoder::new(&mut page)
        .encode(given.as_raw(), given.width(), given.height(), ExtendedColorType::L8)
        .map_err(|error| OcrError::Failed {
            detail: format!("the page could not be prepared: {error}"),
        })?;
    let read_in = |language: &str, page: Vec<u8>| -> Result<Reading, OcrError> {
        let output = run(program, &["stdin", "stdout", "-l", language, "--psm", "3", "tsv"], page, timeout)?;
        if !output.status.success() {
            return Err(failure(program, &output.stderr, Some(language)));
        }
        let mut words = parse_tsv(&String::from_utf8_lossy(&output.stdout));
        for word in &mut words {
            word.left *= back;
            word.top *= back;
            word.width *= back;
            word.height *= back;
        }
        Ok(Reading { words, skew: 0.0 })
    };
    match language {
        Some(language) => read_in(language, page),
        None => match read_in(DEFAULT_LANGUAGE, page.clone()) {
            Err(OcrError::NoLanguage { .. }) => {
                let first = languages(program)?.into_iter().next().ok_or(OcrError::NoLanguage { wanted: None })?;
                read_in(&first, page)
            }
            answer => answer,
        },
    }
}

/// The words in Tesseract's TSV output, in the order given, which is its
/// reading order.
///
/// A row that is not a word, has too few fields, has numbers that are not
/// numbers, or has no text is passed over: a recogniser's output is not
/// worth failing a page for.
fn parse_tsv(tsv: &str) -> Vec<Word> {
    tsv.lines()
        .filter_map(|row| {
            let fields: Vec<&str> = row.splitn(12, '\t').collect();
            let [level, _, _, _, _, _, left, top, width, height, confidence, text] = fields.as_slice() else {
                return None;
            };
            if *level != "5" || text.trim().is_empty() {
                return None;
            }
            let mut word = Word::new(text.trim().to_owned(), left.parse().ok()?, top.parse().ok()?, width.parse().ok()?, height.parse().ok()?);
            word.confidence = confidence.parse().ok().filter(|confidence| (0.0..=100.0).contains(confidence));
            Some(word)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What Tesseract 5.5.0 (Ubuntu 26.04, `eng`) printed for a drawn page
    /// holding "Referral" and "See attached notes." in 12 pt Times New
    /// Roman at 300 dpi, the page sent on standard input as a BMP.
    const SPARSE_TSV: &str = "\
level\tpage_num\tblock_num\tpar_num\tline_num\tword_num\tleft\ttop\twidth\theight\tconf\ttext
1\t1\t0\t0\t0\t0\t0\t0\t2550\t3300\t-1\t
2\t1\t1\t0\t0\t0\t151\t160\t377\t97\t-1\t
3\t1\t1\t1\t0\t0\t151\t160\t377\t97\t-1\t
4\t1\t1\t1\t1\t0\t151\t160\t162\t35\t-1\t
5\t1\t1\t1\t1\t1\t151\t160\t162\t35\t96.791756\tReferral
4\t1\t1\t1\t2\t0\t153\t222\t375\t35\t-1\t
5\t1\t1\t1\t2\t1\t153\t224\t68\t33\t97.001823\tSee
5\t1\t1\t1\t2\t2\t237\t222\t164\t35\t96.130936\tattached
5\t1\t1\t1\t2\t3\t415\t227\t113\t30\t96.637268\tnotes.
";

    /// And what it printed for `--list-langs`.
    const LISTING: &str = "List of available languages in \"/usr/share/tesseract-ocr/5/tessdata/\" (7):\nchi_sim\ndeu\neng\nfra\nosd\npor\nspa\n";

    #[test]
    fn word_rows_become_words_and_every_other_row_is_passed_over() {
        let words = parse_tsv(SPARSE_TSV);
        let texts: Vec<&str> = words.iter().map(|word| word.text.as_str()).collect();
        assert_eq!(texts, ["Referral", "See", "attached", "notes."], "in the order given");
        let first = &words[0];
        assert_eq!((first.left, first.top, first.width, first.height), (151.0, 160.0, 162.0, 35.0));
        assert!(first.confidence.is_some_and(|confidence| (confidence - 96.79).abs() < 0.01));

        // Windows line ends, a word that is only a space, a confidence out
        // of range, a row cut short and a row of rubbish.
        let odd = "5\t1\t1\t1\t1\t1\t10\t20\t30\t40\t95\tword\r\n5\t1\t1\t1\t1\t2\t10\t20\t30\t40\t95\t \n5\t1\t1\t1\t1\t3\t10\t20\t30\t40\t-1\tunsure\n5\t1\t1\n5\t1\t1\t1\t1\t4\tten\t20\t30\t40\t95\tword\nnot a row at all\n";
        let words = parse_tsv(odd);
        assert_eq!(words.iter().map(|word| word.text.as_str()).collect::<Vec<_>>(), ["word", "unsure"]);
        assert_eq!((words[0].confidence, words[1].confidence), (Some(95.0), None));
        // A tab cannot be in a word, but if one were the word keeps it.
        assert_eq!(parse_tsv("5\t1\t1\t1\t1\t1\t1\t2\t3\t4\t90\ta\tb")[0].text, "a\tb");
        assert_eq!(parse_tsv("").len(), 0);
    }

    #[test]
    fn the_language_list_leaves_out_its_heading_and_osd() {
        assert_eq!(parse_languages(LISTING), ["chi_sim", "deu", "eng", "fra", "por", "spa"]);
        assert_eq!(parse_languages("List of available languages (0):\n").len(), 0);
    }

    #[test]
    fn a_missing_program_is_reported_as_missing() {
        let image = GrayImage::from_pixel(40, 30, image::Luma([255]));
        let missing = "paperpath_no_such_ocr_program";
        assert!(matches!(read(missing, &image, None, Duration::from_secs(5)), Err(OcrError::EngineMissing { .. })));
        assert!(matches!(languages(missing), Err(OcrError::EngineMissing { .. })));
    }

    #[test]
    #[should_panic(expected = "must not run the real")]
    fn the_real_tesseract_is_never_run_from_a_unit_test() {
        drop(languages(TESSERACT));
    }

    #[test]
    fn a_failure_is_told_by_what_tesseract_said_of_itself() {
        let no_language = b"Error opening data file /usr/share/tesseract-ocr/5/tessdata/xxx.traineddata\nFailed loading language 'xxx'\nTesseract couldn't load any languages!\n";
        assert_eq!(failure("tesseract", no_language, Some("xxx")), OcrError::NoLanguage { wanted: Some("xxx".to_owned()) });
        assert_eq!(
            failure("tesseract", b"\nError during processing.\n", Some("eng")),
            OcrError::Failed {
                detail: "`tesseract`: Error during processing.".to_owned()
            }
        );
    }

    /// A stand-in for `tesseract`, as a shell script in its own directory,
    /// removed on drop. It records its arguments and how many bytes came in
    /// on standard input, and then does what `body` says.
    #[cfg(unix)]
    struct Stub {
        dir: std::path::PathBuf,
        program: String,
    }

    #[cfg(unix)]
    impl Stub {
        fn new(body: &str) -> Self {
            use std::os::unix::fs::PermissionsExt as _;

            let dir = std::env::temp_dir().join(format!("paperpath_ocr_stub_{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).expect("stub directory");
            let script = dir.join("tesseract-stub");
            let script_text = format!("#!/bin/sh\nprintf '%s\\n' \"$@\" >> \"$0.args\"\ncase \"$1\" in stdin) wc -c > \"$0.bytes\" ;; esac\n{body}\n");
            std::fs::write(&script, script_text).expect("stub script");
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("stub mode");
            let program = script.to_str().expect("a UTF-8 temp path").to_owned();
            Self { dir, program }
        }

        fn recorded(&self, what: &str) -> String {
            std::fs::read_to_string(self.dir.join(format!("tesseract-stub.{what}"))).unwrap_or_default()
        }

        /// Run `call`, again if the kernel refused to execute a script
        /// another test's `fork` still held open for writing.
        fn call<T>(&self, call: impl Fn(&str) -> Result<T, OcrError>) -> Result<T, OcrError> {
            for _ in 0..40 {
                match call(&self.program) {
                    Err(OcrError::Failed { detail }) if detail.contains("busy") => thread::sleep(Duration::from_millis(50)),
                    outcome => return outcome,
                }
            }
            call(&self.program)
        }
    }

    #[cfg(unix)]
    impl Drop for Stub {
        fn drop(&mut self) {
            drop(std::fs::remove_dir_all(&self.dir));
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_page_goes_in_on_standard_input_and_its_words_come_back() {
        let stub = Stub::new(&format!("cat <<'STUB_TSV'\n{SPARSE_TSV}STUB_TSV\necho 'Estimating resolution as 300' >&2"));
        // Larger than a pipe holds, so the write and the read must overlap.
        let image = GrayImage::from_pixel(600, 400, image::Luma([255]));
        let reading = stub.call(|program| read(program, &image, Some("deu"), Duration::from_secs(20))).expect("a reading");
        assert_eq!(reading.words.len(), 4);
        assert_eq!(stub.recorded("args").lines().collect::<Vec<_>>(), ["stdin", "stdout", "-l", "deu", "--psm", "3", "tsv"]);
        // The whole page arrived: a BMP of 600 by 400 gray pixels with its
        // headers and its 256-entry palette.
        assert_eq!(stub.recorded("bytes").trim().parse::<usize>().ok(), Some(14 + 40 + 1024 + 600 * 400));
    }

    #[cfg(unix)]
    #[test]
    fn without_a_language_english_is_tried_and_then_the_first_there_is() {
        let stub = Stub::new(&format!(
            "case \"$1 $4\" in\n'--list-langs '*) printf 'List of available languages (2):\\nosd\\nfra\\n' ;;\n'stdin eng') echo \"Failed loading language 'eng'\" >&2; exit 1 ;;\n'stdin fra') cat <<'STUB_TSV'\n{SPARSE_TSV}STUB_TSV\n;;\nesac"
        ));
        let image = GrayImage::from_pixel(40, 30, image::Luma([255]));
        let reading = stub.call(|program| read(program, &image, None, Duration::from_secs(20))).expect("a reading");
        assert_eq!(reading.words.len(), 4);
        assert!(stub.recorded("args").contains("-l\nfra\n"));
        assert_eq!(stub.call(languages).expect("a list"), ["fra"]);
        // A language asked for by name and missing is not swapped for another.
        assert_eq!(
            stub.call(|program| read(program, &image, Some("eng"), Duration::from_secs(20))).map(|reading| reading.words.len()),
            Err(OcrError::NoLanguage { wanted: Some("eng".to_owned()) })
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_tesseract_that_hangs_is_stopped_at_its_deadline_and_one_that_fails_says_why() {
        let image = GrayImage::from_pixel(40, 30, image::Luma([255]));
        let hung = Stub::new("sleep 30");
        let started = std::time::Instant::now();
        assert_eq!(
            hung.call(|program| read(program, &image, Some("eng"), Duration::from_millis(300))).map(|reading| reading.words.len()),
            Err(OcrError::TimedOut { seconds: 0 })
        );
        assert!(started.elapsed() < Duration::from_secs(20), "and not waited out");

        let broken = Stub::new("echo 'Error during processing.' >&2; echo 'words that must not be repeated'; exit 1");
        let error = broken.call(|program| read(program, &image, Some("eng"), Duration::from_secs(20))).map(|reading| reading.words.len()).unwrap_err();
        assert_eq!(error.to_string(), format!("the text recogniser failed: `{}`: Error during processing.", broken.program));
    }
}
