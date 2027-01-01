//! Search content in the worktree, index, and history.
#![cfg(all(feature = "std", feature = "client"))]
#[path = "interop_cli_support/mod.rs"]
mod support;
use support::{Ctx, write};

#[test]
fn grep_text_and_selection() {
    let Some(c) = Ctx::new("grep-text") else {
        return;
    };
    let p = c.copy("grep");
    write(&p, "a.txt", "hello new\nhello\nhello hello");
    write(&p, "untracked", "hello outside\n");
    write(&p, "ignored.log", "hello ignored\n");
    for flags in [
        &["hello"][..],
        &["-in", "HELLO"],
        &["-n", "--column", "hello"],
        &["-w", "c1"],
        &["-w", "c"],
        &["-H", "-v", "world", "--", "a.txt"],
        &["-l", "world"],
        &["-L", "hello"],
        &["-z", "-l", "."],
        &["-n", "-z", "--column", "hello"],
        &["-c", "hello"],
        &["-h", "-c", "changed"],
        &["-q", "hello"],
        &["-q", "nosuch"],
        &["-m1", "hello"],
        &["-o", "-n", "--column", "hello"],
        &["--heading", "-n", "-m", "2", "."],
        &["--break", "-m1", "."],
        &["-n", "-C1", "changed"],
        &["-n", "-A", "2", "-B", "1", "^c[29]"],
        &["-n", "-C1", "."],
        &["-E", "^c[123]+$"],
        &["-F", "."],
        &["-G", "c[0-9]\\+"],
        &["-e", "hello", "-e", "changed"],
        &["--all-match", "-e", "c9", "-e", "c3"],
        &["--cached", "world"],
        &["--untracked", "hello"],
        &["--untracked", "--no-exclude-standard", "hello"],
        &["--cached", "hello", "--", "*.txt"],
        &["hello", "HEAD", "v1"],
        &["hello", "HEAD:a.txt"],
        &["-n", "changed", "HEAD", "--", "dir/"],
        &["world", "v2"],
        &["-l", "^c", "dir"],
        &["-e", "not here"],
        &["-n", "hello", "--", "a.txt"],
        &["-n", "."],
        &["-e", "["],
    ] {
        let mut args = vec!["grep"];
        args.extend_from_slice(flags);
        c.same(&p, &p, &args);
    }
}

#[test]
fn grep_from_below_root() {
    let Some(c) = Ctx::new("grep-sub") else {
        return;
    };
    let p = c.copy("sub").join("dir");
    for flags in [
        &["."][..],
        &[".", "HEAD"],
        &["--full-name", "."],
        &["hello", "--", "../a.txt"],
        &["-n", "--cached", "."],
    ] {
        let mut args = vec!["grep"];
        args.extend_from_slice(flags);
        c.same(&p, &p, &args);
    }
}

#[test]
fn grep_binary_and_links() {
    let Some(c) = Ctx::new("grep-bin") else {
        return;
    };
    let p = c.copy("binary");
    std::fs::write(p.join("binary"), b"abc\x00yes\nabc\xff\n").unwrap();
    c.git_ok(&p, &["add", "binary"]);
    for flags in [
        &["abc"][..],
        &["-I", "abc"],
        &["-a", "abc"],
        &["-l", "abc"],
        &["-c", "abc"],
        &["--cached", "abc"],
    ] {
        let mut args = vec!["grep"];
        args.extend_from_slice(flags);
        c.same(&p, &p, &args);
    }
    #[cfg(unix)]
    {
        let outside = c.dir("outside");
        write(&outside, "b.txt", "never print this\n");
        std::fs::remove_dir_all(p.join("dir")).unwrap();
        std::os::unix::fs::symlink(&outside, p.join("dir")).unwrap();
        let o = c.pure(&p, &["grep", "never print this"]);
        assert!(!o.ok() && o.stdout.is_empty());
    }
}
