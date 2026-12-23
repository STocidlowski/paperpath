//! The orientation suggestion on rendered pages.
//!
//! `tests/fixtures/orientation/` holds pages drawn by
//! `scripts/make_orientation_fixtures.py` in real fonts: upright all-caps
//! pages and numeric tables, which must never be offered a turn; turned
//! copies of some of them, which may be missed but must never be offered the
//! wrong turn; and mixed-case controls, which must be found. The first version
//! of the detector offered "rotate 180°?" on every upright all-caps page and
//! "90°?" on upright tables; the real-scan corpus had neither.

#[cfg(test)]
mod fixtures {
    use std::path::{
        Path,
        PathBuf,
    };

    use paperpath::image_ops::{
        Orientation,
        decode,
        estimate_orientation,
    };

    fn fixtures() -> Vec<PathBuf> {
        let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/orientation");
        let mut paths: Vec<PathBuf> = std::fs::read_dir(&folder)
            .unwrap_or_else(|error| panic!("read {}: {error}", folder.display()))
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.extension()
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("png"))
            })
            .collect();
        paths.sort();
        assert!(paths.len() >= 40, "the fixture set is missing: {}", paths.len());
        paths
    }

    /// The turn that would make the page upright, from its name.
    fn undo(stem: &str) -> Orientation {
        if stem.ends_with("__rot180") {
            Orientation::UpsideDown
        } else if stem.ends_with("__ccw90") {
            Orientation::Clockwise90
        } else if stem.ends_with("__cw90") {
            Orientation::Anticlockwise90
        } else {
            Orientation::Upright
        }
    }

    #[test]
    fn no_upright_page_and_no_turned_page_is_offered_the_wrong_turn_and_mixed_case_is_found() {
        let mut failures = Vec::new();
        for path in fixtures() {
            let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
            let image = decode(&std::fs::read(&path).unwrap()).unwrap();
            let estimate = estimate_orientation(&image);
            let suggestion = estimate.suggestion();
            let expected = undo(&stem);
            let control = stem.starts_with("mixed_");
            let ok = match (expected, suggestion) {
                (Orientation::Upright, None) => true,
                (Orientation::Upright, Some(_)) => false,
                (turn, Some(offered)) => offered == turn,
                // A missed turn is acceptable, except on the mixed-case controls.
                (_, None) => !control,
            };
            if !ok {
                failures.push(format!(
                    "{stem}: expected {expected:?}, offered {suggestion:?}, {estimate:?}"
                ));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }
}
