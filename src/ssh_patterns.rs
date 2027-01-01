//! OpenSSH pattern lists for configuration and signer matching.

/// Whether any of `patterns` matches `alias`, honouring `!` negation (a matched
/// negated pattern excludes the alias outright).
pub(crate) fn patterns<'a>(
    patterns: impl Iterator<Item = &'a str>,
    value: &str,
    fold: bool,
) -> bool {
    let mut matched = false;
    for item in patterns {
        let name = item.strip_prefix('!').unwrap_or(item);
        if glob_match(name, value, fold) {
            if item.starts_with('!') {
                return false;
            }
            matched = true;
        }
    }
    matched
}

/// Matches an ssh-config host pattern (`*` any run, `?` one char) against `text`.
pub(crate) fn glob_match(pattern: &str, text: &str, fold: bool) -> bool {
    let (p, t) = (pattern.as_bytes(), text.as_bytes());
    // Iterative backtracking wildcard match.
    let (mut pi, mut ti) = (0, 0);
    let (mut star, mut mark) = (None, 0);
    while ti < t.len() {
        if pi < p.len()
            && (p[pi] == b'?'
                || (p[pi] != b'*'
                    && (p[pi] == t[ti] || (fold && p[pi].eq_ignore_ascii_case(&t[ti])))))
        {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star = Some(pi);
            mark = ti;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}
