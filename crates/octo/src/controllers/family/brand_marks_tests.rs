//! The service marks on the Family pages and the dashboard: every `b-svc-*` symbol in
//! `wwwroot/admin/icons.svg` is its `scripts/admin-icons/brands/svc-*.svg` file as
//! `scripts/admin-icons/make_sprite.py` writes it, the marks that are white alone follow the
//! page's color, and the files are the ones `svc-marks.sha256` names (the apps pin the same list).

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

fn repo(path: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").join(path)
}

fn lf_text(path: &Path) -> String {
    let text = std::fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    text.strip_prefix('\u{feff}')
        .unwrap_or(&text)
        .replace("\r\n", "\n")
}

fn brand_files() -> Vec<(String, String)> {
    let dir = repo("scripts/admin-icons/brands");
    let mut files: Vec<(String, String)> = std::fs::read_dir(&dir)
        .expect("the brands folder")
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("svc-") && name.ends_with(".svg"))
        .map(|name| {
            let svg = lf_text(&dir.join(&name));
            (name, svg)
        })
        .collect();
    files.sort();
    files
}

fn without_xml_declarations(svg: &str) -> String {
    let mut out = svg.to_string();
    while let Some(at) = out.find("<?xml") {
        let Some(end) = out[at..].find('>') else {
            break;
        };
        out.replace_range(at..at + end + 1, "");
    }
    out
}

fn one_line(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    let mut run = String::new();
    for c in body.chars() {
        if c.is_whitespace() {
            run.push(c);
            continue;
        }
        out.push_str(if run.contains('\n') { " " } else { run.as_str() });
        run.clear();
        out.push(c);
    }
    out
}

fn sprite_symbol(name: &str, svg: &str) -> String {
    let svg = without_xml_declarations(svg);
    let svg = svg.trim();
    let view_box = svg
        .split("viewBox=\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .unwrap_or_else(|| panic!("{name}: no viewBox"));
    assert!(svg.starts_with("<svg"), "{name}: not an <svg> element");
    let open = svg.find('>').expect("the <svg> tag ends");
    let body = svg[open + 1..]
        .trim_end()
        .strip_suffix("</svg>")
        .unwrap_or_else(|| panic!("{name}: no closing </svg>"))
        .trim();
    assert!(
        !body.contains("id=\""),
        "{name}: make_sprite.py renames ids inside a mark; this test does not, so teach it first"
    );
    format!(
        "<symbol id=\"b-{name}\" viewBox=\"{view_box}\">{}</symbol>",
        one_line(body)
    )
}

#[test]
fn every_service_mark_in_the_sprite_is_its_brand_file() {
    let sprite = lf_text(&repo("wwwroot/admin/icons.svg"));
    let files = brand_files();
    assert_eq!(files.len(), 11, "{files:?}");
    for (file, svg) in &files {
        let name = file.trim_end_matches(".svg");
        let want = sprite_symbol(name, svg);
        let head = format!("<symbol id=\"b-{name}\" ");
        let found: Vec<&str> = sprite
            .lines()
            .filter(|line| line.starts_with(&head))
            .collect();
        assert_eq!(
            found,
            vec![want.as_str()],
            "b-{name} is not its brand file: run python scripts/admin-icons/make_sprite.py"
        );
    }
    let symbols = sprite
        .lines()
        .filter(|line| line.starts_with("<symbol id=\"b-svc-"))
        .count();
    assert_eq!(symbols, files.len(), "every b-svc symbol has its brand file");
}

#[test]
fn the_marks_that_are_white_alone_follow_the_page_color() {
    for name in ["svc-tidal", "svc-qobuz"] {
        let svg = lf_text(&repo(&format!("scripts/admin-icons/brands/{name}.svg")));
        assert!(svg.contains("fill=\"currentColor\""), "{name}");
        assert!(!svg.to_ascii_uppercase().contains("#FFFFFF"), "{name}");
    }
}

#[test]
fn the_brand_files_are_the_ones_their_pin_names() {
    let pin = lf_text(&repo("scripts/admin-icons/brands/svc-marks.sha256"));
    let want: Vec<String> = brand_files()
        .iter()
        .map(|(name, svg)| format!("{}  {name}", hex::encode(Sha256::digest(svg.as_bytes()))))
        .collect();
    let have: Vec<&str> = pin.lines().collect();
    assert_eq!(
        have, want,
        "a service mark changed: pin it in svc-marks.sha256 and regenerate the apps' fixtures/brand-marks.json"
    );
}

#[test]
fn every_import_service_has_its_mark_on_the_family_page_and_the_dashboard() {
    let services = crate::services::imports::tunemymusic::SERVICES;
    let sprite = lf_text(&repo("wwwroot/admin/icons.svg"));
    let admin = lf_text(&repo("wwwroot/admin/admin.js"));
    let badges = admin
        .lines()
        .find(|line| line.starts_with("const IMP_BADGES = new Set(["))
        .expect("IMP_BADGES in admin.js");
    let files: Vec<String> = brand_files().into_iter().map(|(name, _)| name).collect();
    for service in services {
        let id = service.id;
        assert!(
            files.contains(&format!("svc-{id}.svg")),
            "{id}: no scripts/admin-icons/brands/svc-{id}.svg"
        );
        assert!(
            sprite.contains(&format!("\n<symbol id=\"b-svc-{id}\" ")),
            "{id}: no b-svc-{id} in the sprite: add it to icons.json and run make_sprite.py"
        );
        assert!(
            badges.contains(&format!("'{id}'")),
            "{id}: the dashboard's IMP_BADGES leaves it out, so it shows a plain note"
        );
    }
    assert_eq!(files.len(), services.len(), "one mark for each service: {files:?}");
}
