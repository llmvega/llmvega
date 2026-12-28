//! `guide/reference/openai-compatible-providers.md` is written from the code; this fails when it
//! is out of date. `LV_UPDATE_REFERENCE=1 cargo test -p lv-providers --test reference` rewrites it.
//! `guide/providers.md` is written by hand; this fails when a provider is missing from it.

use std::path::{Path, PathBuf};

fn guide(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../guide").join(name)
}

#[test]
fn the_compatible_providers_reference_is_up_to_date() {
    let path = guide("reference/openai-compatible-providers.md");
    let wanted = lv_providers::reference::compatible_providers_markdown();
    if std::env::var_os("LV_UPDATE_REFERENCE").is_some() {
        std::fs::write(&path, &wanted).unwrap();
        return;
    }
    let found = std::fs::read_to_string(&path).unwrap_or_default();
    assert!(
        found == wanted,
        "{} is out of date: run LV_UPDATE_REFERENCE=1 cargo test -p lv-providers --test reference",
        path.display()
    );
}

#[test]
fn every_native_provider_is_on_the_providers_page() {
    let page = std::fs::read_to_string(guide("providers.md")).unwrap();
    let missing: Vec<String> =
        lv_providers::native_ids().into_iter().filter(|id| !page.contains(&format!("| `{id}` |"))).collect();
    assert!(missing.is_empty(), "guide/providers.md has no row for {missing:?}");
}
