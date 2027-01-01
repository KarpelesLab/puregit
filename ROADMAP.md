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

## 1. Hooks and external programs

The CLI can run client and server hooks and an editor. Running programs named by a repository is a security decision:
only what git itself would run, after the `safe.directory` check, never from a tree
being checked out, and always something a library user has to ask for.

- [ ] Optional delayed checkout for process filters **[partial]**. Clean
      and smudge requests run synchronously over protocol v2.
- [ ] `mergetool` **[partial]**: handle delete conflicts, links and submodules.
- [ ] Diff tools **[partial]**: directory mode, shell snippets, persistent
      textconv caching and converted combined diffs.
- [ ] Credential helpers: `credential.helper` and the `credential` protocol. Library
      users can supply a callback.

## 2. Windows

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

## 3. Formats and storage

- [ ] Reftable **[partial]**. Add indexed lookup, large
      multi-block transactions and automatic compaction. Support
      updates across linked-worktree stacks and migration between formats.
- [ ] Untracked cache and file system monitor **[new]**.

## 4. Network and server

- [ ] `http.*` **[partial]**: cookie files, low-speed limits, client
      certificates and remaining TLS and proxy options.
- [ ] SSH configuration **[partial]**. Add canonical and final matching
      passes, more expansion tokens and multiple identity files.
- [ ] Signed pushes **[new]**.
- [ ] Streaming **[partial]**: the largest individual object still has to fit in memory.
- [ ] `bundle-uri` **[partial]**. Add protocol v2 discovery, nested and
      filtered lists, and reuse of creation tokens across fetches.
- [ ] Partial clones **[partial]**. Batch more history reads and support
      promisor-aware connectivity checks during maintenance.
- [ ] LFS **[partial]**: locking, `prune`, `migrate`, pointer extensions, and transfers
      other than `basic`.

## 5. Signing, library and C interface

- [ ] Native SSH signatures with keys other than Ed25519 and native
      allowed signers checks **[partial]**. The CLI uses OpenSSH for both.

## 6. Quality

- [ ] Fuzzing of everything that parses untrusted bytes: packs, pkt-lines, the index,
      trees, patterns, configuration and signatures.

## Not planned

- **GSSAPI/Kerberos for SSH**: there is no pure-Rust GSSAPI implementation.
- **An OpenPGP keyring**: the caller supplies the key to sign or verify with.
- **C plug-ins** of git or libgit2.
- **Bridges to other systems** (`svn`, `p4`, `cvs`), `gitk`, `git gui` and `gitweb`.
- **Commands git itself discourages**: `filter-branch`, `whatchanged`.
