//! `guide/reference/configuration.md` is written from the code; this fails when it is out of date.
//! `LV_UPDATE_REFERENCE=1 cargo test -p lv-config --test reference` rewrites it.

#[test]
fn the_configuration_reference_is_up_to_date() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../guide/reference/configuration.md");
    let wanted = lv_config::reference_markdown();
    if std::env::var_os("LV_UPDATE_REFERENCE").is_some() {
        std::fs::write(&path, &wanted).unwrap();
        return;
    }
    let found = std::fs::read_to_string(&path).unwrap_or_default();
    assert!(
        found == wanted,
        "{} is out of date: run LV_UPDATE_REFERENCE=1 cargo test -p lv-config --test reference",
        path.display()
    );
}

/// Every `yaml` block of the guide that starts with `database:`, as the page shows it.
fn database_blocks(page: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut block: Option<String> = None;
    for line in page.lines() {
        match &mut block {
            None if line == "```yaml" => block = Some(String::new()),
            Some(b) if line == "```" => {
                if b.starts_with("database:") {
                    out.push(std::mem::take(b));
                }
                block = None;
            }
            Some(b) => {
                b.push_str(line);
                b.push('\n');
            }
            None => {}
        }
    }
    out
}

#[test]
fn the_deployment_pages_database_settings_are_valid() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../guide/deployment.md");
    let page = std::fs::read_to_string(&path).unwrap();
    let blocks = database_blocks(&page);
    assert_eq!(blocks.len(), 1, "guide/deployment.md shows the database's settings once");
    let yaml = format!(
        "auth:\n  master_key: sk-0123456789abcdefghij-test\n  key_pepper: 0123456789abcdefghijklmnopqrstuvwxyz\n{}\
         model_groups:\n  - {{name: gpt, deployments: [{{provider: openai, model: gpt-4o-mini, api_key: x}}]}}\n",
        blocks[0]
    );
    let cfg = lv_config::Config::from_yaml(&yaml, &|_| None).unwrap_or_else(|e| panic!("{e}\n{yaml}"));
    let db = cfg.database.unwrap();
    assert!(db.read_url.is_some() && db.aws_iam.is_some(), "the page shows the replica and IAM sign-in");
    assert_eq!((db.min_connections, db.acquire_timeout_secs), (2, 10));
}
