//! Exact escape sequences, including suppression for machine-readable output.
#![cfg(all(feature = "std", feature = "client"))]
#[path = "interop_cli_support/mod.rs"]
mod support;
use support::{Ctx, Tool, assert_same, write};

#[test]
fn color_config_and_output_modes() {
    let Some(c) = Ctx::new("color") else { return };
    let d = c.copy("color");
    for value in [
        "red",
        "bold red blue",
        "ul bold brightgreen",
        "normal blue",
        "reset",
        "bold #112233 99",
        "0 255",
        "nobold dim",
        "italic reverse yellow",
    ] {
        c.same(&d, &d, &["config", "--get-color", "color.test", value]);
    }
    for value in ["true", "false", "always", "auto", "never"] {
        for tty in ["true", "false"] {
            let args = [
                "-c",
                &format!("color.ui={value}"),
                "config",
                "--get-colorbool",
                "color.grep",
                tty,
            ];
            for term in ["dumb", "xterm"] {
                let [git, pure] = [Tool::Git, Tool::Pure]
                    .map(|tool| c.run_full(tool, &d, &args, None, &[("TERM", term)]));
                assert_same(&args, &git, &pure);
            }
        }
    }
    c.same_err(&d, &d, &["config", "--get-colorbool", "color.ui", "bad"]);
    c.same(
        &d,
        &d,
        &[
            "-c",
            "diff.color=always",
            "config",
            "--get-colorbool",
            "color.diff",
            "false",
        ],
    );
    write(&d, "a.txt", "staged\n");
    c.git_ok(&d, &["add", "a.txt"]);
    write(&d, "a.txt", "new new\nmatch\nnew\n");
    write(&d, "untracked", "new\n");
    for args in [
        &["status", "-sb"][..],
        &["status"],
        &["status", "--porcelain=v2", "-b"],
        &["status", "--porcelain", "-b"],
        &["status", "-z"],
        &["branch"],
        &["branch", "-v"],
        &["branch", "--no-color"],
        &["grep", "-n", "--column", "new"],
        &["grep", "-C1", "new"],
        &["grep", "-c", "new"],
        &["grep", "-l", "new"],
        &["grep", "-z", "-n", "new"],
        &["grep", "--no-color", "new"],
        &["grep", "--color=always", "-o", "-n", "new"],
        &["log", "-1", "--oneline"],
        &["log", "--decorate", "--oneline"],
        &["log", "--decorate=full"],
        &[
            "-c",
            "color.decorate.branch=blue",
            "log",
            "--decorate",
            "--oneline",
        ],
        &["log", "-1", "--format=%C(cyan)%h%C(reset) %s"],
        &["log", "-1", "--no-color"],
        &["-c", "color.status.added=bold blue", "status", "-s"],
        &["-c", "color.branch.current=bold cyan", "branch"],
        &["-c", "color.grep.match=blue yellow", "grep", "new"],
    ] {
        let mut command = vec!["-c", "color.ui=always"];
        command.extend_from_slice(args);
        c.same(&d, &d, &command);
    }
}
