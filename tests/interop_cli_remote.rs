//! CLI remote management, discovery and transfers.
#![cfg(all(feature = "std", feature = "client"))]
#[path = "interop_cli_support/mod.rs"]
mod support;
use support::Ctx;

#[test]
fn remote_config_and_url_selection() {
    let Some(c) = Ctx::new("remote-config") else {
        return;
    };
    let (g, p) = c.pair("remotes");
    for d in [&g, &p] {
        c.git_ok(
            d,
            &["config", "url.https://example.test/.insteadOf", "team:"],
        );
        c.git_ok(
            d,
            &["config", "url.https://other.test/.insteadOf", "team:sub/"],
        );
        c.git_ok(
            d,
            &["config", "url.ssh://example.test/.pushInsteadOf", "team:"],
        );
    }
    for args in [
        &["remote", "add", "central", "team:sub/repo"][..],
        &["remote", "add", "central", "nothing"],
        &["remote", "-v"],
        &["remote", "get-url", "central"],
        &["ls-remote", "--get-url", "central"],
        &["remote", "get-url", "--push", "central"],
        &["remote", "set-url", "--push", "central", "private"],
        &["remote", "set-url", "--add", "--push", "central", "extra"],
        &["remote", "set-url", "central", "updated"],
        &["remote", "get-url", "--all", "--push", "central"],
        &["remote", "-v"],
        &["remote", "show", "-n", "central"],
        &["remote", "rename", "central", "new"],
        &["remote", "-v"],
        &["remote", "rm", "new"],
        &["remote", "remove", "missing"],
        &["remote"],
    ] {
        c.same(&g, &p, args);
    }
}

#[test]
fn discovery_tracking_and_rename_packed_refs() {
    let Some(c) = Ctx::new("remote-refs") else {
        return;
    };
    let url = c.fixture().to_str().unwrap();
    let (g, p) = (c.dir("git"), c.dir("pure"));
    for d in [&g, &p] {
        c.git_ok(d, &["clone", "-q", url, "."]);
        c.git_ok(d, &["pack-refs", "--all"]);
    }
    for args in [
        &["ls-remote", "origin"][..],
        &["ls-remote", "--symref", "origin", "HEAD"],
        &["ls-remote", "--tags", "--refs", "origin"],
        &["ls-remote", "--heads", "origin", "f*"],
        &["ls-remote", "--exit-code", "origin", "none"],
        &["remote", "show", "origin"],
        &["remote", "show", "-n", "origin"],
        &["branch", "-u", "origin/feature"],
        &["remote", "rename", "origin", "central"],
        &["config", "branch.main.remote"],
        &["config", "branch.main.merge"],
        &["config", "remote.central.fetch"],
        &["branch", "--unset-upstream"],
        &["branch", "--set-upstream-to=central/main", "main"],
        &["remote", "remove", "central"],
        &["config", "branch.main.remote"],
    ] {
        c.same(&g, &p, args);
        assert_eq!(
            c.git_ok(
                &g,
                &["for-each-ref", "--format=%(refname) %(symref) %(upstream)"]
            ),
            c.git_ok(
                &p,
                &["for-each-ref", "--format=%(refname) %(symref) %(upstream)"]
            ),
            "{args:?}"
        );
    }
}

#[test]
fn remote_rename_cannot_clobber_an_existing_ref() {
    let Some(c) = Ctx::new("remote-protect") else {
        return;
    };
    let p = c.copy("protect");
    c.pure_ok(&p, &["remote", "add", "old", "somewhere"]);
    c.git_ok(&p, &["update-ref", "refs/remotes/old/main", "HEAD"]);
    c.git_ok(&p, &["update-ref", "refs/remotes/new/main", "HEAD~1"]);
    let before = c.state(&p);
    assert!(!c.pure(&p, &["remote", "rename", "old", "new"]).ok());
    assert_eq!(before, c.state(&p));
    assert_eq!(c.pure_ok(&p, &["remote"]).trim(), "old");
}
