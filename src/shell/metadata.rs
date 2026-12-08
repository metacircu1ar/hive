//! Project metadata protected by provider command policies.
use std::ffi::OsStr;

pub(crate) fn protected(name: &OsStr, additional: &[&str]) -> bool {
    name.to_str().is_some_and(|name| {
        let folded = name.chars().fold(String::new(), |mut folded, c| {
            if let Some((_, ascii)) = ALIASES.iter().find(|(alias, _)| *alias == c) {
                folded.push_str(ascii);
            } else {
                folded.push(c.to_ascii_lowercase());
            }
            folded
        });
        PROTECTED.contains(&folded.as_str()) || additional.contains(&folded.as_str())
    })
}
// Unicode 17 default full case folding: these are the only non-ASCII folds
// occurring within this fixed ASCII PROTECTED set. Re-audit when adding names.
// https://www.unicode.org/Public/17.0.0/ucd/CaseFolding.txt
const ALIASES: &[(char, &str)] = &[('ſ', "s"), ('\u{212a}', "k"), ('ﬁ', "fi")];

#[cfg(target_os = "macos")]
pub(crate) fn protected_patterns(name: &str) -> Vec<String> {
    let Some(c) = name.chars().next() else {
        return vec![String::new()];
    };
    let atom = if c.is_ascii_alphabetic() {
        format!("[{}{}]", c, c.to_ascii_uppercase())
    } else {
        c.to_string()
    };
    protected_patterns(&name[c.len_utf8()..])
        .into_iter()
        .map(|suffix| format!("{atom}{suffix}"))
        .chain(ALIASES.iter().flat_map(|(alias, ascii)| {
            name.strip_prefix(ascii).into_iter().flat_map(move |rest| {
                protected_patterns(rest)
                    .into_iter()
                    .map(move |suffix| format!("{alias}{suffix}"))
            })
        }))
        .collect()
}

pub(crate) const PROTECTED: &[&str] = &[
    ".git",
    ".claude",
    ".codex",
    ".mcp.json",
    ".envrc",
    ".husky",
    ".vscode",
    ".idea",
    ".bashrc",
    ".bash_profile",
    ".profile",
    ".zshrc",
    ".zprofile",
    ".zshenv",
];
