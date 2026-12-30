//! CLI parity: `git merge` and everything around a merge in progress. Real
//! `git` and `puregit` run the same commands on two copies of the same
//! repository; output, exit code, work-tree files, index stages, the state files
//! in `.git` and the resulting commits must come out identical.
//!
//! The line merge itself is compared with `git merge-file` on random inputs.
//!
//! Skips (with a notice) when `git` is not on `PATH`, unless
//! `PUREGIT_REQUIRE_GIT=1`.

#![cfg(all(feature = "std", feature = "client"))]

#[path = "interop_cli_support/mod.rs"]
mod support;

use puregit::diff::{ConflictStyle, Merge3Options, merge3_with};

use support::Ctx;

macro_rules! ctx {
    ($label:expr) => {
        match Ctx::new($label) {
            Some(c) => c,
            None => return,
        }
    };
}

/// A small deterministic generator (xorshift), so that failures reproduce.
struct Rng(u64);

impl Rng {
    /// `PUREGIT_FUZZ_SEED` picks another sequence.
    fn new(seed: u64) -> Rng {
        let extra = std::env::var("PUREGIT_FUZZ_SEED")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0);
        Rng((seed ^ extra.wrapping_mul(0x9e37_79b9_7f4a_7c15)) | 1)
    }
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as usize % n
    }
    fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }
}

/// How many random cases to run: `PUREGIT_FUZZ_CASES`, or `default`.
fn cases(default: usize) -> usize {
    std::env::var("PUREGIT_FUZZ_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// A line: one of `letters` different ones, few of them common.
fn random_line(rng: &mut Rng, letters: usize) -> String {
    let n = match rng.chance(30) {
        true => rng.below(2),
        false => rng.below(letters),
    };
    format!("line{n}\n")
}

fn random_text(rng: &mut Rng, letters: usize, max: usize) -> Vec<String> {
    let n = rng.below(max + 1);
    (0..n).map(|_| random_line(rng, letters)).collect()
}

/// A version of `base` with a few runs of lines replaced, added or removed.
fn random_edit(rng: &mut Rng, base: &[String], letters: usize) -> Vec<String> {
    let mut out = base.to_vec();
    for _ in 0..rng.below(5) {
        let at = rng.below(out.len() + 1);
        let end = (at + rng.below(4)).min(out.len());
        let new = random_text(rng, letters, 3);
        out.splice(at..end, new);
    }
    out
}

#[test]
fn random_content_merges_match_merge_file() {
    let ctx = ctx!("merge-file");
    let d = ctx.dir("w");
    std::fs::write(d.join("e"), "").unwrap();
    // Which lines count as changed depends on the diff algorithm; `git merge`
    // uses this one, `git merge-file` only when told to (since git 2.44).
    let probe = ctx.git(
        &d,
        &[
            "merge-file",
            "-p",
            "--diff-algorithm=histogram",
            "e",
            "e",
            "e",
        ],
    );
    if !probe.ok() {
        eprintln!("skipping: git merge-file has no --diff-algorithm");
        return;
    }
    let mut rng = Rng::new(0x5eed);
    for case in 0..cases(150) {
        let letters = [3, 8, 60][case % 3];
        let max = [6, 15, 40][rng.below(3)];
        let base = random_text(&mut rng, letters, max);
        let mut versions = vec![
            random_edit(&mut rng, &base, letters),
            base.clone(),
            random_edit(&mut rng, &base, letters),
        ]
        .into_iter()
        .map(|v| v.concat())
        .collect::<Vec<_>>();
        for v in &mut versions {
            if rng.chance(15) {
                v.pop();
            }
            if rng.chance(10) {
                *v = v.replace('\n', "\r\n");
            }
        }
        for (name, content) in ["ours", "base", "theirs"].iter().zip(&versions) {
            std::fs::write(d.join(name), content).unwrap();
        }
        for (flag, style, union) in [
            ("-p", ConflictStyle::Merge, false),
            ("--diff3", ConflictStyle::Diff3, false),
            ("--zdiff3", ConflictStyle::ZDiff3, false),
            ("--union", ConflictStyle::Merge, true),
        ] {
            let args = [
                "merge-file",
                "-p",
                "--diff-algorithm=histogram",
                flag,
                "ours",
                "base",
                "theirs",
            ];
            let git = ctx.git(&d, &args);
            let options = Merge3Options::new()
                .with_style(style)
                .with_labels(b"ours", b"base", b"theirs")
                .with_union(union);
            let [ours, base, theirs] = [0, 1, 2].map(|i| versions[i].as_bytes());
            let pure = merge3_with(base, ours, theirs, &options);
            assert_eq!(
                git.out(),
                String::from_utf8_lossy(&pure.merged),
                "case {case} {flag} (left: git)\nbase: {:?}\nours: {:?}\ntheirs: {:?}",
                versions[1],
                versions[0],
                versions[2],
            );
            assert_eq!(git.code != 0, pure.conflicted, "case {case} {flag}");
        }
    }
}
