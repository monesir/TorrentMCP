//! Keep the agent's on-demand navigation valid in the packaged skill tree.
use std::{fs, path::Path};

#[test]
fn guides_link_only_to_existing_packaged_files() {
    let skill = Path::new(env!("CARGO_MANIFEST_DIR")).join("skills/torrentx");
    let package = skill.canonicalize().unwrap();
    let links = regex::Regex::new(r"\]\(([^()\s]+)\)").unwrap();
    let mut checked = 0;
    for entry in fs::read_dir(&skill).unwrap() {
        let guide = entry.unwrap().path();
        if guide.extension().and_then(|ext| ext.to_str()) != Some("md") {
            continue;
        }
        let text = fs::read_to_string(&guide).unwrap();
        for link in links.captures_iter(&text) {
            let target = link[1].split('#').next().unwrap();
            if target.is_empty() || target.starts_with("https://") || target.starts_with("http://")
            {
                continue;
            }
            let destination = skill.join(target).canonicalize().unwrap_or_else(|error| {
                panic!("{} links to {target}: {error}", guide.display());
            });
            assert!(
                destination.starts_with(&package) && destination.is_file(),
                "{} links outside its package: {target}",
                guide.display()
            );
            checked += 1;
        }
    }
    assert!(checked > 0);
}
