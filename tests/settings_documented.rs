//! Every environment variable the bot reads is listed in the README's Configuration section,
//! so a new setting can't ship undocumented.

use std::fs;

/// Read by the code but not settings: the environment, test-only knobs, and old names kept
/// working after a rename (the new names are documented).
fn not_a_setting(name: &str) -> bool {
    matches!(
        name,
        "HOME"
            | "XDG_DATA_HOME"
            | "XDG_RUNTIME_DIR"
            | "CRAWLY_URL"
            | "OPENROUTER_API_KEY"
            | "OPENROUTER_URL"
            | "CLOUDFLARE_ACCOUNT_ID"
            | "CLOUDFLARE_API_TOKEN"
    ) || name.contains("TEST")
}

/// Names passed as a string literal to `var(`, `env::var(` or a `pick(` helper.
fn variables_read(source: &str) -> Vec<String> {
    let mut found = Vec::new();
    for call in ["var(\"", "pick(\""] {
        let mut rest = source;
        while let Some(i) = rest.find(call) {
            rest = &rest[i + call.len()..];
            let name: String = rest
                .chars()
                .take_while(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == '_')
                .collect();
            if rest[name.len()..].starts_with('"') && name.len() > 1 {
                found.push(name);
            }
        }
    }
    found
}

#[test]
fn every_setting_is_in_the_readme() {
    let readme = fs::read_to_string("README.md").unwrap();
    let start = readme
        .find("## Configuration")
        .expect("README has a Configuration section");
    let section = &readme[start..];
    let section = match section[3..].find("\n## ") {
        Some(end) => &section[..end + 3],
        None => section,
    };

    let mut missing = Vec::new();
    for entry in fs::read_dir("src").unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "rs") {
            for name in variables_read(&fs::read_to_string(&path).unwrap()) {
                if !not_a_setting(&name)
                    && !section.contains(&format!("`{}`", name))
                    && !missing.contains(&name)
                {
                    missing.push(name);
                }
            }
        }
    }
    missing.sort();
    assert!(
        missing.is_empty(),
        "read by the code but not in README's Configuration section: {}",
        missing.join(", ")
    );
}

#[test]
fn finds_variables_in_source() {
    let src = r#"let a = env::var("ONE"); let b = var("TWO_2"); pick("THREE", "x"); var(name);"#;
    assert_eq!(variables_read(src), vec!["ONE", "TWO_2", "THREE"]);
}
