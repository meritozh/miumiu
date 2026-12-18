//! The desktop's translations (`locales/`, beside `nsh.json`) as NSH's build reads
//! them. `nsh check` only warns when a language lacks a key or a `%{name}`
//! parameter differs (its generated `Translations` type is the union of every
//! language's keys); here either fails.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

fn app_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// Text by language and key, as the bundle hands it to the runtime.
fn bundled_translations() -> BTreeMap<String, BTreeMap<String, String>> {
    let dir = app_dir();
    let config: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("nsh.json")).unwrap()).unwrap();
    let i18n = nsh_bundler::i18n_json(&dir, Some(&config))
        .expect("locales/ reads as rust-i18n files")
        .expect("the desktop has translations");
    let mut i18n: serde_json::Value = serde_json::from_str(&i18n).unwrap();
    serde_json::from_value(i18n["translations"].take()).unwrap()
}

#[test]
fn chinese_and_english_have_the_same_keys_and_parameters() {
    let translations = bundled_translations();
    assert_eq!(translations.keys().map(String::as_str).collect::<Vec<_>>(), ["en", "zh"]);
    // Names the keys a language lacks (against the union of both) and the
    // texts whose `%{name}` parameters differ from English.
    assert_eq!(nsh_bundler::translation_warnings(&translations), Vec::<String>::new());
    for (locale, messages) in &translations {
        for (key, text) in messages {
            assert!(!text.trim().is_empty(), "{locale}.{key} is empty");
        }
    }
}

#[test]
fn each_language_names_itself_for_the_language_setting() {
    let translations = bundled_translations();
    assert_eq!(translations["en"]["language.name"], "English");
    assert_eq!(translations["zh"]["language.name"], "中文");
}
