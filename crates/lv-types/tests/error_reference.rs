//! `guide/reference/errors.md` is written from the code; this fails when it is out of date.
//! `LV_UPDATE_REFERENCE=1 cargo test -p lv-types --test error_reference` rewrites it.

#[test]
fn the_error_reference_is_up_to_date() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../guide/reference/errors.md");
    let wanted = lv_types::error_reference::errors_markdown();
    if std::env::var_os("LV_UPDATE_REFERENCE").is_some() {
        std::fs::write(&path, &wanted).unwrap();
        return;
    }
    let found = std::fs::read_to_string(&path).unwrap_or_default();
    assert!(
        found == wanted,
        "{} is out of date: run LV_UPDATE_REFERENCE=1 cargo test -p lv-types --test error_reference",
        path.display()
    );
}

#[test]
fn every_kind_is_listed_once() {
    use lv_types::ErrorKind;
    for kind in ErrorKind::ALL {
        assert_eq!(ErrorKind::ALL.iter().filter(|k| **k == kind).count(), 1, "{kind:?}");
        assert!(!kind.explanation().is_empty());
    }
}
