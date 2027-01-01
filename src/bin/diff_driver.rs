//! Reusable per-driver diff settings. Attribute lookups are batched by Differ.
use super::*;
use regex::bytes::Regex;

#[derive(Default)]
pub(super) struct Driver {
    pub binary: Option<bool>,
    pub word_regex: Option<String>,
    headings: Vec<(bool, Regex)>,
}

impl Driver {
    pub fn binary(value: bool) -> Self {
        Self {
            binary: Some(value),
            ..Self::default()
        }
    }
    pub fn load(repo: &Repository, name: &str) -> Result<Self, Fail> {
        let config = repo.effective_config()?;
        let get = |key| config.get("diff", Some(name), key);
        let binary = get("binary").and_then(status_bool);
        let (patterns, syntax) = if let Some(patterns) = get("xfuncname") {
            (patterns, search::Syntax::Extended)
        } else if let Some(patterns) = get("funcname") {
            (patterns, search::Syntax::Basic)
        } else {
            (builtin(name), search::Syntax::Extended)
        };
        let mut headings = Vec::new();
        for pattern in patterns.lines() {
            let exclude = pattern.starts_with('!');
            let re = syntax.compile(pattern.trim_start_matches('!'), false)?;
            headings.push((exclude, re));
        }
        Ok(Self {
            binary,
            headings,
            word_regex: get("wordregex").map(str::to_owned),
        })
    }

    pub fn hunks(&self, old: &[u8], new: &[u8], options: &puregit::diff::HunkOptions) -> Vec<u8> {
        if self.headings.is_empty() {
            return puregit::diff::hunks(old, new, options);
        }
        puregit::diff::hunks_with_heading(old, new, options, |line| self.heading(line))
    }

    pub fn heading<'a>(&self, line: &'a [u8]) -> Option<&'a [u8]> {
        if self.headings.is_empty() {
            return matches!(line.first(),Some(b) if b.is_ascii_alphabetic() || b"_$".contains(b))
                .then_some(line);
        }
        let line = line.strip_suffix(b"\n").unwrap_or(line);
        for (exclude, re) in &self.headings {
            if let Some(caps) = re.captures(line) {
                if *exclude {
                    return None;
                }
                return caps.get(1).or_else(|| caps.get(0)).map(|m| m.as_bytes());
            }
        }
        None
    }
}

// Capture only the declaration so indentation inside an impl or class is omitted.
fn builtin(name: &str) -> &'static str {
    match name {
        "rust" => {
            r#"^[ \t]*((?:pub(?:\([^)]*\))?\s+)?(?:(?:async|unsafe|const|default|extern(?:\s+"[^"]*")?)\s+)*(?:fn|struct|enum|union|trait|mod|impl|macro_rules!|type)\b.*)"#
        }
        "python" => r"^[ \t]*((?:class|(?:async[ \t]+)?def)[ \t]+.*)",
        "go" => r"^((?:func|type)[ \t].*)",
        "ruby" => r"^[ \t]*((?:class|module|def)[ \t]+.*)",
        "markdown" => r"^(#{1,6}[ \t]+.*)",
        "html" => r"^[ \t]*(<[hH][1-6]\b.*)",
        "tex" => r"^(\\(?:part|chapter|(?:sub)*section|(?:sub)?paragraph)\*?\{.*)",
        "bash" => {
            r"^[ \t]*((?:function[ \t]+[A-Za-z_][A-Za-z_0-9]*.*|[A-Za-z_][A-Za-z_0-9]*[ \t]*\(\).*))"
        }
        "cpp" | "java" | "csharp" | "php" => {
            r"!^[ \t]*(?:if|while|for|switch|catch|return|else|throw)\b
^[ \t]*((?:.*\b(?:struct|class|interface|enum|namespace|trait)[ \t]+.*|[a-zA-Z_$][^;=]*\([^;]*))$"
        }
        _ => "",
    }
}
