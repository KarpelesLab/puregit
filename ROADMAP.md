# puregit roadmap

What puregit does not do yet. What it does is in the [README](README.md), and
what changed in the [CHANGELOG](CHANGELOG.md): finished items are removed from
here, not ticked off. The order within a section is a suggestion.

Each item is marked with what there is to build on:

- **[cli]** the library can do it, the `puregit` command cannot;
- **[new]** nothing is there yet;
- **[partial]** works within the limits described.

**Rules for everything below**

- No C toolchain and no `*-sys` crates. File system and system access go through
  `toctou` and `oscall`.
- The core stays `no_std + alloc`; `std` and the network are features.
- Behaviour, output and exit codes are compared with real git in `tests/interop_*`.
- Nothing may lose work that git would keep. Work tree paths go through `WorkDir`.

## 1. Windows

CI builds and tests on Windows, and everyday commands work. Missing:

- [ ] The local time zone: commits are in UTC unless `TZ` is a POSIX rule. Needs the
      system's zone data, through `oscall`.
- [ ] The `safe.directory` ownership check: `oscall` does not report the owner of a
      file there. Until then, opening a repository made by someone else gives no
      warning.
- [ ] File metadata **[partial]**: index entries record Windows timestamps.
      Keep checking file contents until a reliable change time is available
      for detecting same-size edits with a restored modification time.
- [ ] Long paths, reserved names (`nul`, `con`) and 8.3 short names (`RUNNER~1`) in
      `includeIf "gitdir:"`: find out what git does and test it.
- [ ] Real `git daemon` client tests, which are skipped there.

On macOS, the host name is not available for guessing an e-mail address, and file
names are not converted between Unicode forms (`core.precomposeUnicode`).

## 2. Formats and storage

- [ ] Untracked cache **[partial]**. Share Git's `UNTR` index extension
      and support systems without Unix directory change times.
- [ ] File system monitor **[partial]**. Add the built-in daemon and
      support split, sparse and case-insensitive indexes.

## 3. Network and server

- [ ] `http.*` **[partial]**: encrypted client key prompts and remaining
      TLS and proxy options.
- [ ] Streaming **[partial]**: delta reconstruction, external thin-pack bases
      and some checkout and conversion paths still need full objects in memory.
- [ ] LFS **[partial]**: lockable file permissions on Windows, shared
      lock state with Git LFS, `prune`, `migrate` and transfers other than `basic`.

## 4. Quality

- [ ] Fuzzing of everything that parses untrusted bytes: packs, pkt-lines, the index,
      trees, patterns, configuration and signatures.

## Not planned

- **GSSAPI/Kerberos for SSH**: there is no pure-Rust GSSAPI implementation.
- **An OpenPGP keyring**: the caller supplies the key to sign or verify with.
- **C plug-ins** of git or libgit2.
- **Bridges to other systems** (`svn`, `p4`, `cvs`), `gitk`, `git gui` and `gitweb`.
- **Commands git itself discourages**: `filter-branch`, `whatchanged`.
