//! Metadata checks shared by fsck and receive-pack.
use crate::config::Config;
use alloc::string::String;

/// Whether some file system could take `name` for `.gitmodules`: in any case,
/// with trailing dots or spaces, by its short name, or with code points in it
/// that HFS+ ignores.
pub(crate) fn is_dot_gitmodules(name: &[u8]) -> bool {
    if name.len() < 8 || (name.is_ascii() && !matches!(name.first(), Some(b'.' | b'g' | b'G'))) {
        return false;
    }
    let text = String::from_utf8_lossy(name);
    let text: String = (text.chars())
        .filter(|c| {
            !matches!(c, '\u{200c}'..='\u{200f}' | '\u{202a}'..='\u{202e}'
                | '\u{206a}'..='\u{206f}' | '\u{feff}')
        })
        .map(|c| c.to_ascii_lowercase())
        .collect();
    let text = text.split(':').next().unwrap_or_default();
    let text = text.trim_end_matches(['.', ' ']);
    text == ".gitmodules" || matches!(text.strip_prefix("gitmod~"), Some("1" | "2" | "3" | "4"))
}

/// Checks a `.gitmodules` file for what has been used to attack those who clone
/// a repository with its submodules.
pub(crate) fn gitmodules_issue(payload: &[u8]) -> Option<(&'static str, &'static str)> {
    // Git only warns about one it cannot parse.
    let Some(config) = core::str::from_utf8(payload)
        .ok()
        .and_then(|text| Config::parse(text).ok())
    else {
        return Some(("gitmodulesParse", "could not parse gitmodules blob"));
    };
    for name in config.subsections("submodule") {
        if name.split(['/', '\\']).any(|part| part == "..") {
            return Some(("gitmodulesName", "disallowed submodule name"));
        }
        let has = |key: &str, bad: fn(&str) -> bool| {
            (config.get_all("submodule", Some(name), key))
                .into_iter()
                .any(bad)
        };
        if has("url", |url| {
            url.starts_with('-') || url.contains('\n') || url.to_ascii_lowercase().contains("%0a")
        }) {
            return Some(("gitmodulesUrl", "disallowed submodule url"));
        }
        if has("path", |path| path.starts_with('-')) {
            return Some(("gitmodulesPath", "disallowed submodule path"));
        }
        if has("update", |update| update.starts_with('!')) {
            return Some(("gitmodulesUpdate", "disallowed submodule update setting"));
        }
    }
    None
}
