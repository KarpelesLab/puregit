#![cfg(all(unix, feature = "std", feature = "client"))]
#[path = "interop_cli_support/mod.rs"]
mod support;
use std::fs;
use support::{Ctx, write};

#[test]
fn filters_around_encoding_and_eol() {
    let Some(c) = Ctx::new("filter") else { return };
    let (g, p) = c.pair("single");
    let name = "a b'c.f";
    for d in [&g, &p] {
        write(d, ".gitattributes", "*.f filter=case text eol=crlf\n");
        write(d, name, "orange\r\n");
        c.git_ok(d, &["config", "filter.case.clean", "tr a-z A-Z"]);
        c.git_ok(d, &["config", "filter.case.smudge", "tr A-Z a-z"]);
        c.git_ok(d, &["config", "filter.case.required", "true"]);
    }
    assert!(c.same(&g, &p, &["add", "."]).1.ok());
    let obj = format!(":{name}");
    assert_eq!(
        c.same(&g, &p, &["cat-file", "blob", &obj]).1.stdout,
        b"ORANGE\n"
    );
    assert_eq!(
        c.same(&g, &p, &["cat-file", "--filters", &obj]).1.stdout,
        b"orange\r\n"
    );
    let id = c.git_ok(&g, &["rev-parse", &obj]);
    c.same(
        &g,
        &p,
        &["cat-file", "--filters", "--path=sample.f", id.trim()],
    );
    for d in [&g, &p] {
        fs::remove_file(d.join(name)).unwrap();
    }
    assert!(c.same(&g, &p, &["checkout-index", "-a"]).1.ok());
    assert_eq!(
        fs::read(g.join(name)).unwrap(),
        fs::read(p.join(name)).unwrap()
    );
    c.same(&g, &p, &["status", "--porcelain"]);
    let mut repo = puregit::Repository::open(&p).unwrap();
    assert!(
        repo.convert_to_repository(name.as_bytes(), b"foo", false)
            .is_err()
    );
    repo.set_filter_handler(Some(std::sync::Arc::new(|_, request| {
        assert_eq!(request.driver, "case");
        assert_eq!(request.input, b"foo");
        Ok(Some(b"ok\r\n".to_vec()))
    })));
    assert_eq!(
        repo.convert_to_repository(name.as_bytes(), b"foo", false)
            .unwrap(),
        b"ok\n"
    );
    for d in [&g, &p] {
        c.git_ok(d, &["config", "filter.case.clean", "false"]);
        write(d, name, "new\r\n");
    }
    let before = fs::read(p.join(".git/index")).unwrap();
    assert!(!c.same(&g, &p, &["add", name]).1.ok());
    assert_eq!(before, fs::read(p.join(".git/index")).unwrap());
    assert!(
        c.same(&g, &p, &["-c", "filter.case.required=false", "add", name])
            .1
            .ok()
    );
    assert_eq!(
        c.same(&g, &p, &["cat-file", "blob", &obj]).1.stdout,
        b"new\n"
    );
}

#[test]
fn name_is_one_argument_and_executables_must_be_outside_checkout() {
    let Some(c) = Ctx::new("filterargs") else {
        return;
    };
    let d = c.copy("r");
    let name = "quoted ' name$.abc";
    write(&d, name, "bytes");
    write(&d, ".gitattributes", "*.abc filter=example\n");
    write(c.root(), "clean", "#!/bin/sh\nprintf '%s\\n' \"$1\"\ncat\n");
    support::set_exec(&c.root().join("clean"));
    c.git_ok(
        &d,
        &[
            "config",
            "filter.example.clean",
            &format!("'{}' %f", c.root().join("clean").display()),
        ],
    );
    c.git_ok(&d, &["config", "filter.example.required", "true"]);
    assert!(c.same(&d, &d, &["hash-object", name]).1.ok());
    write(&d, "driver", "#!/bin/sh\ntouch unwanted\ncat\n");
    support::set_exec(&d.join("driver"));
    assert!(
        !c.pure(
            &d,
            &["-c", "filter.example.clean=./driver", "hash-object", name]
        )
        .ok()
    );
    assert!(!d.join("unwanted").exists());
}

const PROCESS: &str = r#"
import sys
r, w = sys.stdin.buffer, sys.stdout.buffer
def read_list():
    data = []
    while True:
        prefix = r.read(4)
        if not prefix: sys.exit()
        n = int(prefix, 16)
        if not n: return data
        data.append(r.read(n-4))
def send(*lines):
    for line in lines:
        for start in range(0, len(line), 30000):
            chunk = line[start:start+30000]
            w.write(b'%04x' % (len(chunk)+4) + chunk)
    w.write(b'0000')
    w.flush()
assert read_list() == [b'git-filter-client\n',b'version=2\n']
send(b'git-filter-server\n', b'version=2\n')
caps = read_list()
assert b'capability=clean\n' in caps
send(b'capability=clean\n',b'capability=smudge\n')
with open('.git/starts','ab') as f: f.write(b'x')
while True:
    meta = dict(line[:-1].split(b'=',1) for line in read_list())
    data = b''.join(read_list())
    if meta[b'pathname'].startswith(b'bad'):
        send(b'status=error\n')
        continue
    send(b'status=success\n')
    send(data.upper() if meta[b'command'] == b'clean' else data.lower())
    send()
"#;

#[test]
fn process_filter_reuse_binary_data_and_errors() {
    if std::process::Command::new("python3")
        .arg("--version")
        .output()
        .is_err()
    {
        return;
    }
    let Some(c) = Ctx::new("process-filter") else {
        return;
    };
    let (g, p) = c.pair("process");
    write(c.root(), "driver.py", PROCESS);
    let command = format!("python3 '{}'", c.root().join("driver.py").display());
    for d in [&g, &p] {
        write(d, ".gitattributes", "*.f filter=test\n");
        c.git_ok(d, &["config", "filter.test.process", &command]);
        c.git_ok(d, &["config", "filter.test.clean", "false"]);
        c.git_ok(d, &["config", "filter.test.required", "true"]);
        fs::write(d.join("binary.f"), b"hello\0world\n".repeat(20000)).unwrap();
        write(d, "other.f", "words");
        write(d, "empty.f", "");
    }
    assert!(c.same(&g, &p, &["add", "."]).1.ok());
    assert_eq!(fs::read(p.join(".git/starts")).unwrap(), b"x");
    assert_eq!(
        c.same(&g, &p, &["cat-file", "blob", ":other.f"]).1.stdout,
        b"WORDS"
    );
    c.same(&g, &p, &["cat-file", "--filters", ":binary.f"]);
    for d in [&g, &p] {
        write(d, "bad.f", "will fail");
    }
    assert!(!c.same(&g, &p, &["add", "bad.f"]).1.ok());
    assert!(
        c.same(
            &g,
            &p,
            &[
                "-c",
                "filter.test.required=false",
                "hash-object",
                "bad.f",
                "other.f"
            ]
        )
        .1
        .ok()
    );
}

const DELAY: &str = r#"
assert b'capability=delay\n' in caps
send(b'capability=clean\n', b'capability=smudge\n', b'capability=delay\n')
waiting = {}
mode = sys.argv[1]
def trace(message):
    with open('.git/requests','ab') as f: f.write(message+b'\n')
while True:
    meta = dict(line[:-1].split(b'=',1) for line in read_list())
    if meta[b'command'] == b'list_available_blobs':
        trace(b'list')
        names = sorted(waiting, reverse=True)[:2]
        if mode == 'missing': names = []
        if mode == 'repeat': names = names + names
        send(*(b'pathname='+n+b'\n' for n in names))
        send(b'status=success\n')
        continue
    path = meta[b'pathname']
    data = b''.join(read_list())
    if meta[b'command'] == b'clean':
        data = data.upper()
    elif b'can-delay' in meta and path != b'fast.f':
        assert meta[b'can-delay'] == b'1'
        trace(b'delay '+path)
        waiting[path] = data
        send(b'status=delayed\n')
        continue
    elif path in waiting:
        trace(b'finish '+path)
        assert not data and b'can-delay' not in meta
        data = waiting.pop(path).lower()
    else:
        data = data.lower()
    send(b'status=success\n')
    send(data)
    send()
"#;

#[test]
fn delayed_filter_checkout_resubmits_ready_paths_without_content() {
    if std::process::Command::new("python3")
        .arg("--version")
        .output()
        .is_err()
    {
        return;
    }
    let Some(c) = Ctx::new("delay") else { return };
    let (g, p) = c.pair("delay");
    let (greeting, _) = PROCESS.split_once("send(b'capability=clean").unwrap();
    write(c.root(), "delay.py", &format!("{greeting}{DELAY}"));
    let command = |mode: &str| format!("python3 '{}' {mode}", c.root().join("delay.py").display());
    let files = ["a file.f", "dir/b.f", "dir/c.f", "fast.f"];
    for d in [&g, &p] {
        write(d, ".gitattributes", "*.f filter=sample\n");
        for path in files {
            write(d, path, &path.to_uppercase());
        }
        c.git_ok(d, &["add", "."]);
        c.git_ok(d, &["commit", "-qm", "files"]);
        c.git_ok(d, &["config", "filter.sample.process", &command("ok")]);
        c.git_ok(d, &["config", "filter.sample.required", "true"]);
        for path in files {
            fs::remove_file(d.join(path)).unwrap();
        }
    }
    let args = ["restore", "--", "*.f"];
    let (a, b) = c.both(&g, &p, &args);
    assert!(a.ok() && b.ok(), "{} {}", a.err(), b.err());
    for d in [&g, &p] {
        for path in files {
            assert_eq!(fs::read(d.join(path)).unwrap(), path.as_bytes());
        }
        let requests = fs::read_to_string(d.join(".git/requests")).unwrap();
        assert!(requests.contains("delay a file.f\ndelay dir/b.f\ndelay dir/c.f\nlist\nfinish dir/b.f\nfinish dir/c.f\nlist\nfinish a file.f\n"),"{requests}");
    }
    c.same(&g, &p, &["cat-file", "--filters", ":a file.f"]);
    let dest = c.root().join("clone");
    c.pure_ok(
        c.root(),
        &[
            "-c",
            &format!("filter.sample.process={}", command("ok")),
            "-c",
            "filter.sample.required=true",
            "clone",
            "-q",
            p.to_str().unwrap(),
            dest.to_str().unwrap(),
        ],
    );
    let trace = dest.join(".git/requests");
    assert!(
        fs::read_to_string(&trace)
            .unwrap()
            .contains("finish dir/c.f")
    );
    let index = puregit::Repository::open(&dest).unwrap().index().unwrap();
    for path in files {
        assert_eq!(fs::read(dest.join(path)).unwrap(), path.as_bytes());
        assert_eq!(
            index.get(path.as_bytes()).unwrap().size as usize,
            path.len()
        );
    }
    c.git_ok(&dest, &["config", "filter.sample.process", &command("ok")]);
    c.git_ok(&dest, &["config", "filter.sample.required", "true"]);
    fs::remove_file(&trace).unwrap();
    c.pure_ok(&dest, &["switch", "--detach", "HEAD~1"]);
    c.pure_ok(&dest, &["switch", "main"]);
    assert!(
        fs::read_to_string(&trace)
            .unwrap()
            .contains("finish dir/c.f")
    );
    for mode in ["missing", "repeat"] {
        c.git_ok(&p, &["config", "filter.sample.process", &command(mode)]);
        for path in files {
            write(&p, path, "local edit");
        }
        assert!(!c.pure(&p, &args).ok());
        for path in files {
            assert_eq!(fs::read(p.join(path)).unwrap(), b"local edit");
        }
    }
    c.pure_ok(
        &p,
        &["-c", "filter.sample.required=false", "restore", "--", "*.f"],
    );
    assert_eq!(fs::read(p.join("a file.f")).unwrap(), b"A FILE.F");
    assert_eq!(fs::read(p.join("fast.f")).unwrap(), b"fast.f");
}
