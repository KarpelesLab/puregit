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

## 1. Next

### Wrong results

Where puregit answers differently from git without saying so. These come first.

- [ ] Alternates of alternates **[partial]**: a repository that borrows objects from one
      that borrows them from a third does not find the third one's, and reports them
      missing. Follow the chain as git does, with its depth limit and a guard against
      cycles, and honour `GIT_ALTERNATE_OBJECT_DIRECTORIES`. `prune` and `gc` must
      not take borrowed objects for missing or for their own.
- [ ] `refs/replace` and grafts **[new]**: ignored, so `log`, `merge-base` and everything
      built on them can see another history than git. Apply replacements when reading
      objects, but not in `fsck`, `prune`, packing and transfers, which need the real
      ones; honour `GIT_NO_REPLACE_OBJECTS` and `core.useReplaceRefs`, do not use the
      commit-graph while replacements exist, and add the `replace` command.

### Large repositories

- [ ] Keep fetched packs as packs **[partial]**: clone and fetch hold a pack in memory
      and write every object of it as a loose file. Write the pack to disk as it
      arrives, complete a thin one, index it (`index-pack`), and unpack only small ones
      (`fetch.unpackLimit`). The same for pushes received, without giving up that a
      refused push leaves nothing behind.
- [ ] A complete `gc` **[partial]**: only loose objects are packed, and existing packs
      are never combined, so they pile up. Add a full repack with deltas across packs,
      respecting `.keep`, then `pack-refs`, reflog expiry, a grace period or cruft
      packs for unreachable objects, and `gc --auto`. Objects of every worktree count
      as reachable.

### Everyday commands

- [ ] `fetch`, `pull`, `push` and `ls-remote` **[cli]**: refspecs, upstreams,
      `--prune`, `--tags`, `--force-with-lease`, progress, `FETCH_HEAD`. `pull`
      needs only fetch and merge at first, `--rebase` later.
- [ ] `remote` and `branch --set-upstream-to` **[new]**: add, remove, rename,
      set-url, show.
- [ ] `restore` and `checkout [<tree>] -- <path>` **[new]**: undo changes to single
      files; `reset -- <path>` belongs with it.
- [ ] `commit --amend`, `-F`, an editor for messages, `--signoff`, `--author`,
      `--date` and committing given paths **[new]**.

## 2. Commands

### Rewriting and moving work

- [ ] `cherry-pick` and `revert` **[new]**: on top of the three-way merge, with
      `--continue`, `--skip` and `--abort`.
- [ ] `rebase` **[new]**: with `--onto`, autostash, then `--interactive` and autosquash.
- [ ] `stash` **[new]**: push, pop, apply, list, show, drop, `--include-untracked`.
      `merge --autostash` follows from it.
- [ ] `clean` **[new]**.
- [ ] `apply`, `am` and `format-patch` **[new]**.

### History and search

- [ ] `log` **[partial]**: `--graph`, `--author`, `--grep`, `--since`/`--until`,
      `--follow`, `--first-parent`, `--merges`, `--reverse`, `--decorate`, and the
      `short`, `full` and `fuller` formats.
- [ ] `blame` **[new]**.
- [ ] `grep` **[new]**, and `log -S`/`-G`.
- [ ] `bisect` **[new]**.
- [ ] `describe`, `name-rev`, `shortlog` and `cherry` **[new]**, with `.mailmap`.
- [ ] `rev-list` **[cli]**: scripts depend on it.
- [ ] `branch` and `tag` **[partial]**: `--contains`, `--merged`, `--sort`, `-v`, `-m`,
      `tag -s`.
- [ ] `notes`, `range-diff` and `rerere` **[new]**.

### Clone, submodules and worktrees

- [ ] `clone` options **[partial]**: `--depth` and `--filter` **[cli]**, `--branch`,
      `--single-branch`, `--mirror`, `--recurse-submodules`, `--shared`, `--reference`.
- [ ] `submodule` **[new]**: init, update, add, sync, status, foreach. Submodules are
      opened and shown in `status`, but never fetched or checked out. `.gitmodules`
      comes from strangers: its names, paths and URLs need git's checks.
- [ ] `sparse-checkout` **[new]**: skip-worktree entries are respected, but patterns are
      neither read nor applied.
- [ ] `worktree move` and `repair`, `add --orphan`, and a branch made from a remote
      one **[new]**.
- [ ] `init --separate-git-dir` for an existing repository, and `mv` of a submodule
      listed in `.gitmodules` **[new]**.

### Merge, diff and status

- [ ] `merge` **[partial]**: `--squash`, `-X ours`/`theirs`, `-s ours`, `--signoff`, more
      than one branch at once (octopus).
- [ ] `diff` **[partial]**: word diff, `--patience` and `--histogram`, whitespace options,
      language-specific hunk headings (`diff=rust`).
- [ ] `status` **[partial]**: `-b`, `-z`, `--porcelain=v2`, and the state of a `rebase`.
- [ ] `add -p` and the other interactive modes **[new]**.

### Plumbing for scripts

- [ ] `for-each-ref`, `show-ref`, `update-ref`, `symbolic-ref` **[cli]**.
- [ ] `update-index`, `diff-index`, `diff-files`, `checkout-index` **[new]**.
- [ ] `pack-objects`, `index-pack`, `upload-pack`, `receive-pack`, `http-backend`,
      `daemon` **[cli]**.
- [ ] `check-attr`, `merge-file`, `merge-tree` **[cli]**; `check-ref-format`, `var`,
      `count-objects`, `interpret-trailers` **[new]**.
- [ ] `archive`, `bundle`, `fast-export` and `fast-import` **[new]**.
- [ ] `config` **[partial]**: `--global`, `--system`, `--file`, `--show-origin`, editing.
- [ ] Completion for zsh and fish **[new]**; bash is there.

## 3. Hooks and external programs

None are run today. Running programs named by a repository is a security decision:
only what git itself would run, after the `safe.directory` check, never from a tree
being checked out, and always something a library user has to ask for.

- [ ] Client hooks: `pre-commit`, `prepare-commit-msg`, `commit-msg`, `post-commit`,
      `pre-merge-commit`, `post-checkout`, `post-merge`, `pre-push`, `pre-rebase`.
- [ ] Server hooks: `pre-receive`, `update`, `post-receive`, `post-update`,
      `reference-transaction`. Callbacks in Rust exist for the update and post-receive
      steps.
- [ ] `core.hooksPath`, and `--no-verify`.
- [ ] Clean and smudge filters other than LFS, including the long-running process
      protocol. A filter marked `required` is an error until then.
- [ ] `textconv`, external diff and merge drivers, `difftool` and `mergetool`.
- [ ] Credential helpers: `credential.helper` and the `credential` protocol. Library
      users can supply a callback.
- [ ] Aliases, a pager (`core.pager`) and colour.

## 4. Windows

CI builds and tests on Windows, and everyday commands work. Missing:

- [ ] The local time zone: commits are in UTC unless `TZ` is a POSIX rule. Needs the
      system's zone data, through `oscall`.
- [ ] The `safe.directory` ownership check: `oscall` does not report the owner of a
      file there. Until then, opening a repository made by someone else gives no
      warning.
- [ ] File times in index entries: they are written as zero, so git and puregit compare
      such files by content, which is slower.
- [ ] Symbolic links: always checked out as plain files, as with
      `core.symlinks=false`. Create real ones where the system permits it.
- [ ] Long paths, reserved names (`nul`, `con`) and 8.3 short names (`RUNNER~1`) in
      `includeIf "gitdir:"`: find out what git does and test it.
- [ ] Real `git daemon` client tests, which are skipped there.

On macOS, the host name is not available for guessing an e-mail address, and file
names are not converted between Unicode forms (`core.precomposeUnicode`).

## 5. Formats and storage

- [ ] Split index (`core.splitIndex`) **[new]**: refused with an error.
- [ ] Version 1 pack indexes **[new]**: refused with an error.
- [ ] Reftable **[new]**.
- [ ] Commit-graph **[partial]**: generation data version 2, Bloom filters and split
      graphs are ignored.
- [ ] Sparse index, untracked cache and file system monitor **[new]**.
- [ ] Encodings other than UTF-8 and UTF-16 for `working-tree-encoding` **[new]**.

## 6. Network and server

- [ ] `url.<base>.insteadOf`, `http.proxy`, `http.extraHeader` and the other `http.*`
      settings **[new]**.
- [ ] `~/.ssh/config` **[partial]**: `Include`, `Match`, token expansion, `ProxyJump`.
- [ ] Push options, signed pushes and `receive.shallowUpdate` **[new]**.
- [ ] `git://` daemon **[partial]**: serves one connection at a time, fetches only.
- [ ] Streaming **[partial]**: packs are built, sent and received in memory, which
      limits how large a repository can be served or cloned.
- [ ] `bundle-uri`, and partial clones that fetch missing objects on demand in every
      command rather than only at checkout **[partial]**.
- [ ] LFS **[partial]**: locking, `prune`, `migrate`, pointer extensions, and transfers
      other than `basic`.

## 7. Signing, library and C interface

- [ ] `commit -S`, `tag -s`, `verify-commit`, `verify-tag` and the `gpg.*` and
      `user.signingKey` settings **[cli]**.
- [ ] SSH signatures with keys other than Ed25519, and the allowed signers file **[new]**.
- [ ] C interface **[partial]**: reads repositories, references, commits and blobs. Add
      trees, the index, diff, status, writing and remotes.
- [ ] Configuration: `GIT_CONFIG_COUNT`, `includeIf "hasconfig:"`, `config --worktree`
      **[new]**.
- [ ] `fsck` **[partial]**: dangling objects inside packs, and git's per-check settings.

## 8. Quality

- [ ] Benchmarks against git, run regularly: clone, `status`, `log`, `diff` and merge on
      a large repository. One merge with 35,000 files took 1.9 s, and git 0.4 s.
- [ ] Fuzzing of everything that parses untrusted bytes: packs, pkt-lines, the index,
      trees, patterns, configuration and signatures.
- [ ] Interop tests against several versions of git in CI, as messages and defaults
      change between them.
- [ ] Split `src/bin/git.rs`, now about 9,500 lines, into a file per command.

## Not planned

- **GSSAPI/Kerberos for SSH**: there is no pure-Rust GSSAPI implementation.
- **An OpenPGP keyring**: the caller supplies the key to sign or verify with.
- **C plug-ins** of git or libgit2.
- **Bridges to other systems** (`svn`, `p4`, `cvs`), `gitk`, `git gui` and `gitweb`.
- **Commands git itself discourages**: `filter-branch`, `whatchanged`.
