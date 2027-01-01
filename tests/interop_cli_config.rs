//! Configuration precedence, source attribution and edits.
#![cfg(all(feature = "std", feature = "client"))]
#[path = "interop_cli_support/mod.rs"]
mod support;
use support::{Ctx, Tool, assert_same, write};

#[test]
fn config_sources_and_multivalues() {
    let Some(c) = Ctx::new("config-origins") else {
        return;
    };
    let (g, p) = c.pair("sources");
    for args in [
        &["config", "--local", "--show-origin", "core.bare"][..],
        &[
            "config",
            "--file",
            "extra.cfg",
            "--add",
            "custom.repeat",
            "first",
        ],
        &[
            "config",
            "-f",
            "extra.cfg",
            "--add",
            "custom.repeat",
            "second",
        ],
        &[
            "config",
            "--file=extra.cfg",
            "--show-origin",
            "--get-all",
            "custom.repeat",
        ],
        &["config", "--file", "extra.cfg", "--null", "--list"],
        &[
            "config",
            "--file",
            "extra.cfg",
            "--unset-all",
            "custom.repeat",
        ],
        &["config", "--file", "extra.cfg", "--get", "custom.repeat"],
        &["config", "--local", "extensions.worktreeConfig", "true"],
        &["config", "--worktree", "cow.color", "red"],
        &["config", "--show-origin", "cow.color"],
        &["config", "--local", "cow.color"],
        &["config", "--global", "cow.color", "blue"],
        &["config", "--global", "--show-origin", "cow.color"],
        &["config", "--get-all", "cow.color"],
    ] {
        c.same(&g, &p, args);
    }
    let env = [
        ("GIT_CONFIG_COUNT", "2"),
        ("GIT_CONFIG_KEY_0", "cow.color"),
        ("GIT_CONFIG_VALUE_0", "green"),
        ("GIT_CONFIG_KEY_1", "cow.color"),
        ("GIT_CONFIG_VALUE_1", "yellow"),
    ];
    let args = ["config", "--show-origin", "--get-all", "cow.color"];
    let git = c.run_full(Tool::Git, &g, &args, None, &env);
    let pure = c.run_full(Tool::Pure, &p, &args, None, &env);
    assert_same(&args, &git, &pure);
    assert!(pure.out().ends_with("command line:\tyellow\n"));
}

#[test]
fn hasconfig_looks_ahead_and_refuses_self_reference() {
    let Some(c) = Ctx::new("config-urls") else {
        return;
    };
    let (g, p) = c.pair("url");
    for dir in [&g, &p] {
        write(dir, ".git/extra", "[custom]\nanswer = yes\n");
        c.git_ok(
            dir,
            &[
                "config",
                "includeIf.hasconfig:remote.*.url:https://example.org/**.path",
                "extra",
            ],
        );
        c.git_ok(
            dir,
            &[
                "config",
                "remote.other.url",
                "https://example.org/team/project",
            ],
        );
    }
    c.same(&g, &p, &["config", "--show-origin", "custom.answer"]);
    assert_eq!(c.pure_ok(&p, &["config", "custom.answer"]).trim(), "yes");
    for (tool, dir) in [(Tool::Git, &g), (Tool::Pure, &p)] {
        write(dir, ".git/extra", "[include]\npath = second\n");
        write(
            dir,
            ".git/second",
            "[remote \"forbidden\"]\nurl=https://example.org/project\n",
        );
        assert_eq!(
            c.run(tool, dir, &["config", "--get", "remote.forbidden.url"])
                .code,
            128
        );
    }
}

#[test]
fn system_file_and_standalone_edits() {
    let Some(c) = Ctx::new("config-system") else {
        return;
    };
    let dir = c.dir("outside");
    let path = dir.join("system");
    let env = [("GIT_CONFIG_SYSTEM", path.to_str().unwrap())];
    for tool in [Tool::Git, Tool::Pure] {
        let result = c.run_full(
            tool,
            &dir,
            &["config", "--system", "custom.key", "value"],
            None,
            &env,
        );
        assert!(result.ok(), "{}", result.err());
        let result = c.run_full(
            tool,
            &dir,
            &["config", "--system", "custom.key"],
            None,
            &env,
        );
        assert_eq!(result.out(), "value\n");
    }
}

#[test]
fn edits_preserve_unrelated_text_and_permissions() {
    let Some(c) = Ctx::new("config-edit") else {
        return;
    };
    let p = c.dir("files");
    write(
        &p,
        "cfg",
        "# heading\n[example]\n  # keep this\n  answer = before\n  keep = \" other \"\n",
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(p.join("cfg"), std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    c.pure_ok(&p, &["config", "--file", "cfg", "example.answer", "after"]);
    assert_eq!(
        c.git_ok(&p, &["config", "--file", "cfg", "example.answer"])
            .trim(),
        "after"
    );
    let text = std::fs::read_to_string(p.join("cfg")).unwrap();
    assert!(text.contains("# heading\n[example]\n  # keep this\n"));
    assert!(text.ends_with("  keep = \" other \"\n"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(p.join("cfg"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
    write(&p, "cfg.lock", "other writer");
    assert!(
        !c.pure(
            &p,
            &["config", "--file", "cfg", "example.answer", "changed"]
        )
        .ok()
    );
    assert_eq!(std::fs::read_to_string(p.join("cfg")).unwrap(), text);
}

#[test]
#[cfg(unix)]
fn edit_named_config_with_editor() {
    use std::os::unix::fs::PermissionsExt;
    let Some(c) = Ctx::new("config-editor") else {
        return;
    };
    let dir = c.dir("edit");
    let editor = c.root().join("editor");
    std::fs::write(
        &editor,
        "#!/bin/sh\nprintf '[example]\\nanswer = yes\\n' > \"$1\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&editor, std::fs::Permissions::from_mode(0o755)).unwrap();
    for tool in [Tool::Git, Tool::Pure] {
        write(&dir, "custom", "[example]\nanswer = no\n");
        let result = c.run_full(
            tool,
            &dir,
            &["config", "--file", "custom", "--edit"],
            None,
            &[("GIT_EDITOR", editor.to_str().unwrap())],
        );
        assert!(result.ok(), "{}", result.err());
        assert_eq!(
            c.git_ok(&dir, &["config", "--file", "custom", "example.answer"])
                .trim(),
            "yes"
        );
    }
}

#[test]
fn regular_expression_config_queries() {
    let Some(c) = Ctx::new("config-regexp") else {
        return;
    };
    let p = &c.copy("options");
    for (key, v) in [
        ("demo.One.value", "A"),
        ("demo.One.value", "B"),
        ("demo.Two.key", "alpha"),
        ("demo.other", "beta"),
    ] {
        c.git_ok(p, &["config", "--add", key, v]);
    }
    for args in [
        &["config", "--get-regexp", "^DEMO\\."][..],
        &["config", "--get-regexp", "^demo\\.One\\.value$", "!^B"],
        &["config", "--get-regexp", "^demo\\.one\\.value$"],
        &[
            "config",
            "--show-origin",
            "--get-regexp",
            "^demo",
            "alpha|beta",
        ],
        &["config", "--null", "--get-regexp", "^demo"],
        &["config", "--name-only", "--get-regexp", "^demo"],
        &["config", "--get-all", "demo.One.value", "^A"],
        &["config", "--get", "--fixed-value", "demo.One.value", "B"],
        &[
            "config",
            "--get",
            "--default",
            "unspecified",
            "demo.missing",
        ],
        &["config", "--get-regexp", "["],
        &["config", "--get-regexp", "^demo", "["],
    ] {
        c.same_err(p, p, args);
    }
    if c.git(p, &["config", "get", "demo.One.value"]).ok() {
        for args in [
            &["config", "get", "--regexp", "^demo"][..],
            &[
                "config",
                "get",
                "--all",
                "--show-names",
                "--regexp",
                "^demo",
            ],
            &["config", "get", "--value=^A", "demo.One.value"],
        ] {
            c.same(p, p, args);
        }
    }
}
