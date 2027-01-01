# puregit

[![CI](https://github.com/KarpelesLab/puregit/actions/workflows/ci.yml/badge.svg)](https://github.com/KarpelesLab/puregit/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/puregit.svg)](https://crates.io/crates/puregit)
[![docs.rs](https://img.shields.io/docsrs/puregit)](https://docs.rs/puregit)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

A pure-Rust implementation of git, written from scratch in the spirit of
`libgit2` — the object model, packfiles, references, the staging index, and the
*smart* transfer protocol, as both a **client and a server**, over **HTTP and
SSH**.

puregit is built on the same first-party, no-C-toolchain foundation as its
sibling crates:

- **[`purecrypto`](https://crates.io/crates/purecrypto)** — SHA-1 / SHA-256 for
  object names and native commit and tag signatures.
- **[`compcol`](https://crates.io/crates/compcol)** — zlib for loose objects and
  packfiles.
- **[`charcode`](https://crates.io/crates/charcode)** — character set conversion.
- **[`puressh`](../puressh)** — the SSH transport.
- **[`rsurl`](../rsurl)** — the HTTP(S) transport.

There is **no C in the dependency tree** and **no `*-sys` crate** — the whole
stack compiles with nothing but a Rust toolchain.

## Design: a `no_std` core and a `std` shell

The crate is split so the engine that manipulates git data is portable and the
parts that touch a socket, a clock, or the real filesystem are isolated behind
features:

```
┌─────────────────────────────────────────────────────────────┐
│ std shell (feature `std`)                                    │
│   vfs::StdFs · Repository · worktree · transport::{http,ssh} │
└─────────────────────────────────────────────────────────────┘
┌─────────────────────────────────────────────────────────────┐
│ no_std + alloc core                                          │
│   oid · hash · object · odb · pack · refs · index · config   │
│   protocol (pkt-line · capabilities · fetch/push negotiation)│
└─────────────────────────────────────────────────────────────┘
```

The core is `#![no_std]` (with `alloc`); it never names `std`. Filesystem
access goes through the [`Vfs`](src/vfs/mod.rs) trait, so the same repository
logic runs over the real disk ([`StdFs`](src/vfs/std_impl.rs)), an in-memory
store, or any custom backend. The wire protocols are **sans-IO** — the
negotiation layer transforms byte buffers and the transport owns the socket,
the same architecture as `puressh` and `rsurl`.

## What works today

**puregit clones real repositories from GitHub over HTTPS**, and round-trips
clone / fetch / push over an in-process transport — the object engine,
protocol, client, and server all work end to end and are byte-compatible with
canonical git (puregit-created history passes `git fsck`; a real GitHub clone
matches git's HEAD, history, and checkout exactly).

- **Object engine** — SHA-1 / SHA-256 ids; blob/tree/commit/tag parse +
  serialize (signed commits and annotated tags round-trip byte-for-byte); the
  combined loose + packed object database with delta resolution across backends,
  nested alternates and `GIT_ALTERNATE_OBJECT_DIRECTORIES`.
  With `std`, use `ObjectDatabase::open_stream` for type and size lookups
  and `ObjectStream::copy_to` to check and copy an object. Loose objects
  and full pack entries stream in bounded memory. Delta reconstruction
  can still require the complete object. Discard partial output on error.
- **Packfiles** — read (random access + delta chains, v1/v2 `.idx`), write
  (`PackWriter` + `.idx` generation), and complete and index received thin packs
  (`index_pack_prefix`, `index_pack_file`, `fetch.unpackLimit`). Large existing
  packs are read on demand. `stream_pack` emits one object at a time and
  keeps a window of delta bases. With `std`, full entries over 1 MiB
  stream through the compressor and indexer. A delta can still require
  its entire base in memory. TCP and SSH transfers use this writer
  and stage received packs on disk. Smart HTTP pushes spill large
  request bodies to a temporary file for replay.
- **Maintenance** — `repack -ad` consolidates packs, excluding kept, promisor
  and cruft packs. `gc` and `gc --auto` pack refs, expire reflogs, and check
  the indexes, HEADs and reflogs of linked worktrees. Per-ref retention patterns
  apply to GC and `reflog expire --all`. Unreachable objects retain their
  individual timestamps in cruft packs. Use `gc --[no-]cruft`,
  `gc.cruftPacks` or `repack --cruft -d [--cruft-expiration=<date>]`.
  `multi-pack-index write --incremental` adds an immutable layer for
  new packs, `multi-pack-index verify` checks the chain and GC refreshes
  existing indexes before retiring packs. The default grace period is two weeks. As with git, avoid concurrent writers with `--prune=now`.
- **Reachability** — object-graph closure, the fetch/push object set, and a
  commit `RevWalk`. Use `Repository::history()` for revision walks with replacement
  refs and grafts, and `Repository::objects()` to read the physical objects.
  `commit-graph write --reachable` caches levels, parents and corrected commit
  dates. Add `--split` for incremental layers, or `--split=replace` to rebuild
  a chain. `commit-graph verify` compares metadata with the stored objects.
  Revision counts and range exclusions can use this cache. Add
  `--changed-paths` to compute Bloom filters for faster history walks
  limited to one file or directory.
- **References / index / config** — loose + `packed-refs` + symrefs; the `DIRC`
  v2/v3/v4 index with `write-tree`; the `.git/config` INI format.
  `init` and `clone` accept `--ref-format=reftable` for SHA-1 and SHA-256.
  Read Git's compacted stacks and compressed reflogs. Write checked ref
  batches, including atomic pushes, under `tables.list.lock`.
  `pack-refs` compacts the stack and verifies the reconstructed records
  before publication. Large transactions use multiple blocks, with
  separate indexes for refs and compressed logs. Individual ref lookups
  seek through the index from newest to oldest and binary search the
  restart points in each candidate block. A single reflog read follows
  the log index and inflates only the blocks covering that name. Appending
  a log uses table headers and footers to find the next transaction number.
  Writes automatically combine
  similarly sized recent tables and leave a large base table in place.
  Linked worktrees keep private refs and reflogs in their own stacks.
  Updates lock and validate every affected stack before publishing.
  Each stack changes atomically. A failure during publication can leave
  some of the new lists visible.
  Use `refs migrate --ref-format=reftable` or `--ref-format=files` with
  exclusive access to a repository without linked worktrees. Migration
  verifies a staged copy before replacing the old store. Use `--dry-run`
  to inspect the copy or `--no-reflog` to discard reflog history. Each
  rename is atomic, but the whole migration is not crash-atomic. During
  publication, the original store is held in the staging directory under
  `previous/`. Keep a backup before migrating.
  See [remaining storage work](ROADMAP.md#2-formats-and-storage).
- **Clone** a branch, tag, mirror, shallow history or filtered object set.
  Use `clone --bundle-uri=<uri>` to seed a clone from a local or HTTP(S)
  bundle or a v1 list of bundles. Lists support `all` and `any` modes,
  nested lists, relative links and creation token ordering. Web lists
  are limited to the same origin. Partial clones accept matching filtered
  bundles and mark their packs for on-demand retrieval. The CLI publishes verified tips under `refs/bundles/`
  before fetching from the origin. Shallow options are incompatible.
  Enable `transfer.bundleURI` for protocol v2 discovery during smart HTTP
  clones. The server advertises its configured list when
  `uploadpack.advertiseBundleURIs` is true. For an explicit list using
  `bundle.heuristic=creationToken`, ordinary fetches reuse
  `fetch.bundleURI` and `fetch.bundleCreationToken`. Dry runs, atomic
  updates, appended fetches and shallow fetches skip this optimization.
  History reads in partial clones fetch missing objects from configured
  promisor remotes. Archive, grep, history searches, blame copy detection,
  checkout, restore and patch output batch selected blob requests.
  Use `--no-lazy-fetch` before the command or set
  `GIT_NO_LAZY_FETCH=1` to disable automatic downloads. Library callers
  opt in with `Repository::set_promisor_handler` and can batch requests
  with `prefetch_objects`. Physical object store queries stay local.
  `--shared` and `--reference` borrow objects from another local repository.
  The source must keep those objects for as long as the clone needs them.
- **Remotes** can be added, renamed, inspected or removed with `remote`.
  Use `branch -u` to set an upstream and `ls-remote` to inspect advertised refs.
  `fetch` supports refspecs, tags, pruning, depth, `--atomic` and `FETCH_HEAD`.
  Use `fetch --porcelain` or `push --porcelain` for per-ref records on stdout.
  Dry runs preview the changes without updating refs. Fetch and
  single-branch clone follow tags in the selected history over the network.
  `pull`
  uses fast-forward, merge or rebase according to the command flags,
  branch settings, `pull.ff` and `pull.rebase`. Divergent branches require
  an explicit policy. `push` can update multiple refs with `--atomic`,
  `--force-with-lease`, branch tracking and deletion. Local transfers use the
  same receive rules as the server, including its default fast-forward policy.
  Use `push --signed`, `--signed=if-asked`, `--no-signed` or `push.gpgSign`
  to control push certificates. Signing covers ref updates, the advertised
  nonce and push options, using the configured commit signing program.
  Required signing fails if the receiver does not support certificates.
  Library clients can pass a signing callback to `client::push_with_signing`.
  Shallow clones can push to a complete repository. To let pushes add a
  shallow boundary, enable `receive.shallowUpdate` on the receiver.
- **Configuration** includes system, global, local, worktree and command
  settings, including URL-conditional includes. Pass options with `-c` and
  `--config-env`. Use `alias.<name>` for quoted command aliases or explicit
  `!` shell aliases. Shell aliases run from the repository root with
  `GIT_PREFIX` set. Terminal output supports `--paginate`, `--no-pager`,
  `GIT_PAGER`, `pager.<command>`, `core.pager` and `PAGER`. Pager commands
  accept quoted arguments without shell expansion. Select the checkout with `-C`, `--git-dir` and
  `--work-tree`. Use `config --show-origin`
  to inspect their sources or `config --file <path> --edit` to open a file.
- **Terminal colors** follow `color.ui` and command-specific settings for
  status, branches, grep, log, show and diff. Configure individual slots
  with named colors, palette numbers or RGB values. Use `config --get-color`
  and `--get-colorbool` in scripts. Porcelain status stays uncolored.
- **Tree walks** use `walk::visit_tree` for ordered traversal with optional
  subtree skipping and detection of cyclic replacement trees.
- **Untracked cache** — set `core.untrackedCache=true` to let `status`
  reuse listings for unchanged directories on Unix. The cache lives in
  the worktree's Git directory as `puregit-untracked`. It checks the
  index checksum, directory identity and both timestamps. Ignore files
  are read on every scan. `GIT_OPTIONAL_LOCKS=0` prevents cache writes.
- **File monitor** — point `core.fsmonitor` at a trusted Git v2 hook to
  have `status` skip clean tracked files on case-sensitive worktrees.
  The hook runs in the worktree root and must report every change since
  the token, or return `/` to request a full scan. The CLI can start
  from Git's `FSMN` index extension and keeps its own token and dirty
  bitmap in `puregit-fsmonitor` in the worktree's Git directory.
  Split and sparse indexes, hook failures and unsupported configurations
  fall back to ordinary scans. Library users can opt in with
  `status::status_with_monitor`.
- **Worktree diffs** read the index once and skip regular file contents
  when exact, non-racy stat data matches. Status, diffs and index refresh
  can check large unconverted files and basic LFS files in a fixed-size
  buffer. Use `hash::hash_object_reader` to hash a known-length object
  from a stream, or `hash-object --no-filters` for files on disk.
  Use `Repository::write_blob_stream` or `write_lfs_stream` to store
  known-length files. Large plain and basic LFS files use this path
  during staging. `hash-object -w --no-filters` streams large files too.
  The raw and name formats
  support `-z` and patches accept `--abbrev`, `--full-index` and `--binary`.
  Binary patches include forward and reverse data for use with Git.
- **Message trailers** can be read or edited with `interpret-trailers`
  and added with `commit --trailer`. Supports configured keys, separators,
  placement and duplicate policies, and preserves patch text after a divider.
- **Patch series** can be exported with `format-patch` to an mbox stream or
  individual files. Select a range, a count or paths, configure subjects,
  numbering, addresses, signatures and sign-offs, and include binary data.
  Existing output files are protected against replacement. Split mboxes
  with `mailsplit` and extract metadata, messages and patches with
  `mailinfo`, including folded headers, multipart and encoded messages.
- **Mailbox imports** use `am` to apply patches as commits, preserving authors
  and dates. Inspect a stopped patch with `--show-current-patch`, stage
  resolutions and use `--continue`, or choose `--skip`, `--retry`, `--abort`
  or `--quit`. Imports use per-worktree state and protect dirty index entries.
- **Patch application** supports `apply` with `--check`, `--cached`,
  `--index`, `-R`, path stripping and selection, whitespace fixes,
  recounting and change summaries. Use `--reject` to apply matching text
  hunks and save the rest in new `.rej` files. Parse Git and unified diffs including
  binary data, modes, copies and renames. Validate preimages before writing.
  `apply --3way` and `am -3` can reconstruct the original blob for content
  merges. Inspect unresolved index stages with `ls-files -u` or select
  `--ours`, `--theirs` or `--union` during three-way application.
- **Interactive staging** with `add -i` includes status, update, revert,
  adding untracked files, patch selection and staged diff review. Select
  files by number, range or unique prefix.
- **Interactive changes** use `add -p`, `commit -p`, `reset -p`,
  `stash -p`, `restore -p` and `checkout -p` on text files. Restore hunks
  from an explicit tree, select the index or worktree, or update both.
  Split hunks, jump between them, search, edit and select changes. The
  `patch` module parses, splits, reverses and applies unified hunks.
- **Bisection** finds a change with `bisect start`, `good`, `bad`, `skip`,
  `next` and `reset`. Use custom terms, paths, `--first-parent`,
  `--no-checkout`, `visualize`, `log`, `replay` and automated tests with
  `bisect run`. Git and puregit can resume each other's searches.
  `rev-list` accepts `--bisect`, `--bisect-all` and `--bisect-vars`.
- **Line history** uses `blame` and `annotate` to trace lines through renames
  and merges. Use `--reverse A..B` to find the last commit that still held
  each line of a file in A. Trace moved lines with `-M` or copies with `-C`.
  Repeat `-C` to consider unchanged files at file creation or in every
  commit. Select line, pattern and function ranges with `-L`, compare
  external text with `--contents`, or request `--porcelain`,
  `--line-porcelain` or `--incremental`. Changed-path Bloom filters let
  the walk skip runs of commits that leave the file alone. Skip formatting
  commits with `--ignore-rev`, `--ignore-revs-file` or `blame.ignoreRevsFile`.
  Enable `blame.markIgnoredLines` and `blame.markUnblamableLines` to
  distinguish reassigned lines from ones that could not be traced.
- **Notes** attach messages to objects in separate histories. Use `notes`
  to list, show, add, append, edit, copy, remove and prune annotations.
  Select histories with `--ref`, `log --notes=<ref>` or `show --notes=<ref>`.
  The `%N` format placeholder prints the note text. Select notes for
  `commit --amend`, `rebase` and `notes copy --for-rewrite` with
  `notes.rewriteRef`. Choose overwrite, ignore, concatenate or
  `cat_sort_uniq` with `notes.rewriteMode`. Merge histories with
  `notes merge`. Resolve conflicting notes in `NOTES_MERGE_WORKTREE`
  and finish with `notes merge --commit` or cancel with `--abort`.
- **Archives** use `archive` to produce tar, tar.gz, tgz and ZIP files.
  Pathspecs, prefixes, additional files, timestamps, `export-ignore`
  and `export-subst` are supported. `get-tar-commit-id` reads the commit
  recorded in the archive.
- **Offline transfers** use `bundle create`, `list-heads`, `verify` and
  `unbundle` for full or incremental v2 and v3 bundles. Clone and fetch
  directly from a local bundle. Pack bytes stream through the on-disk
  indexer. Filtered bundles require a promisor remote and cannot be cloned.
- **Object queries** stream responses using `cat-file --batch` and
  `--batch-check`. With `--batch-command`, send `info` or `contents`
  followed by an object name. Add `--buffer` to queue commands until
  `flush` or EOF. Use `-Z` for NUL-delimited input and output.
  `--batch-all-objects` includes alternates and ignores replacements.
  Formats support `objectname`, `objecttype`, `objectsize`, `objectmode`
  and `rest`. Filter with `blob:none`, `blob:limit=<size>` or
  `object:type=<type>`.
- **Repository information** includes `var` for logical variables and
  `count-objects -vH` for loose and packed storage, garbage, redundant
  loose objects and alternates.
- **Repository checks** use `fsck --strict`, per-message `fsck.<id>`
  severities and `fsck.skipList` for known historical objects. Inspect
  loose and packed refs, roots, tags and unreachable objects, or recover
  dangling content with `--lost-found`. A connectivity-only walk checks
  the presence of referenced blobs without loading their contents.
  In a partial clone, `fsck`, `prune` and `gc` check connectivity offline.
  They tolerate missing targets named by objects in marked promisor packs.
  A missing local dependency still blocks deletion. The walk follows
  locally present parents even at a promisor boundary, so Git can show
  additional dangling tips with `--connectivity-only`.
- **Sparse checkout** selects directories in cone mode or uses ordered
  patterns with `--no-cone`. Use `sparse-checkout set`, `add`, `list`,
  `check-rules`, `reapply` and `disable` to manage a worktree. Local edits
  stay visible when narrowing the checkout. Branch switches and hard
  resets honor the selection. In cone mode, `--sparse-index` represents
  excluded directories by tree ID. Inspect the compact form using
  `ls-files --sparse` or `Repository::sparse_index`. Normal index reads
  expand directories into individual tracked files.
- **Split indexes** store a shared base and a small per-worktree delta.
  Set `core.splitIndex` or use `update-index --split-index` and
  `--no-split-index`. Inspect the base with `rev-parse --shared-index-path`.
  `splitIndex.maxPercentChange` controls when to write a fresh base.
  Older shared files are retained for other readers.
- **Index plumbing** includes `update-index` with batch stdin and index-info
  records, cache entries, refresh, chmod, assume-unchanged, skip-worktree,
  add and remove. Inspect stages and flags with `ls-files -sv`. Use
  `write-tree --prefix=src/` to get a subtree ID or `--missing-ok` to
  allow object IDs absent from the local store.
- **Batch staging** uses `Repository::stage_paths` to apply many edits in memory.
  Acquire `Repository::lock_index` before reading, then prepare and publish once.
- **Client hooks** — the CLI runs commit, merge, checkout, pre-rebase,
  pre-push and post-rewrite hooks. It honors `core.hooksPath` and
  `--no-verify`, and supports `hook run`. Hook programs must live outside
  the checked-out files. Hooks in the repository's Git directory are
  supported. Library operations never start hook programs implicitly.
- **Server hooks** — local pushes and CLI receive-pack services run
  `pre-receive`, `update`, `reference-transaction`, `post-receive` and
  `post-update` from the destination Git directory. Incoming objects are
  available to checks through a private quarantine. Enable
  `receive.advertisePushOptions` to forward `push -o` and `push.pushOption`
  values to the pre- and post-receive hooks. Embedded receivers can register
  per-push Rust callbacks with `Repository::set_receive_hooks`.
  Set `receive.certNonceSeed` to a private random value to advertise signed
  pushes. The CLI verifies the signature, nonce and options before running
  `pre-receive`. Both receive hooks get the certificate blob ID in
  `GIT_PUSH_CERT` and the verified signer, key and status. To require a
  signature, reject pushes without `GIT_PUSH_CERT` in `pre-receive`.
  Embedded receivers must implement `ReceiveHooks::verify_certificate`.
  Stateful connections consume the challenge once. For stateless RPC across
  processes, explicitly set `receive.certNonceSlop` to the number of seconds
  to accept a challenge. Reuse within this window is possible.
- **Local porcelain** — `add`, `rm`, `mv`, `commit`, `status` with rename
  detection, `log`, checkout and `reset`. Checkout and merge refuse to overwrite
  uncommitted or untracked work. Merges follow renamed files and directories,
  leave conflicts in the index and work tree, and can be continued or aborted.
  Octopus merges combine multiple branches in order and stop before writing
  files on an intermediate conflict. `merge-base` supports `--octopus`,
  `--all` and `--independent`.
  Use `-Xours` or `-Xtheirs` to resolve conflicting regions, `-s ours` to keep
  the current tree, `--signoff` for a trailer and `--squash` to stage the result.
  Use `merge --autostash` or `merge.autoStash` to set local changes aside
  until you finish or abort the merge. Quitting keeps them on the stash stack.
  Save and restore local work with `stash push`, `list`, `show`, `apply`,
  `pop`, `drop` and `clear`. Use `-u` to save untracked files, `-k` to keep
  staged changes and `--index` to restore staging on apply or pop.
  Preview untracked file removal with `clean -n`. Use `-d` to include
  directories, `-x` to include ignored files and `-X` for ignored files only.
  `reset --merge` unwinds a merge while keeping unrelated local edits.
  Set `rerere.enabled=true` to remember how you resolved a textual
  conflict and reuse it on later merges, rebases and patch applications.
  Review remembered resolutions with `rerere status`, `remaining` and
  `diff`. Use `rerere forget <path>` to retrain a resolution, `clear`
  to discard pending records, and `gc` to expire old ones. Replayed
  changes stay unstaged unless you set `rerere.autoUpdate` or pass
  `--rerere-autoupdate`.
  `cherry-pick` and `revert` accept individual commits or ranges, a mainline
  parent for merges, signoffs, conflict preferences and `--no-commit`.
  Rebase a branch with `rebase [--onto <newbase>] [<upstream> [<branch>]]`.
  Use `--autostash` to preserve local changes. Inspect remaining steps and
  conflicts with `status` and resume in either Git or puregit.
  Edit the replay order with `rebase -i` or `--edit-todo`. Supported actions
  include pick, edit, reword, squash, fixup, drop, break, exec, label,
  reset, merge and update-ref. Recreate branch structure with
  `--rebase-merges` or `pull --rebase=merges`. Use `rebase-cousins` to
  move branches that forked before the upstream as well.
  Use `--update-refs` to move local branches with
  the rewritten commits, except branches checked out in a worktree. Run
  a command after each commit with `-x` or `--exec`. Use
  `--reschedule-failed-exec` to retry on continuation. Use
  `--autosquash` to place `fixup!`, `squash!` and `amend!` commits after
  their targets. The sequence editor follows `GIT_SEQUENCE_EDITOR` and
  `sequence.editor`, then the commit editor.
  Resume a sequence with `--continue`, `--skip`, `--abort` or `--quit`.
- **Work tree safety** — every path is looked up beneath the open work tree with
  symbolic links refused (`toctou`), so a hostile tree or a directory swapped for
  a link cannot redirect a read or a write outside it.
- **Ignore rules and attributes** — nested `.gitignore` and `.gitattributes`,
  `info/exclude`, `core.excludesFile`, `core.ignoreCase`; configuration from the
  system, user and repository files with includes. Inspect attribute values
  with `check-attr` in the work tree, the index or a chosen tree.
- **Line endings and encodings** — `core.autocrlf`, `core.eol`, `core.safecrlf` and
  the `text`, `eol`, `ident` and `working-tree-encoding` attributes. Convert
  UTF-16 and UTF-32, ISO-8859 families, Windows code pages, Shift-JIS,
  EUC-JP, GB18030, Big5 and other charsets supported by `charcode`.
  Use `core.checkRoundtripEncoding` to reject lossy conversions on add.
  Also supports `merge.renormalize` and `add --renormalize`.
- **Linked worktrees, submodules' work trees and separate git directories** — opened
  as git does. `init --separate-git-dir` also moves existing main repositories
  on the same filesystem and reconnects linked checkouts and
  submodules. `mv` updates submodule gitfiles and stages the new paths
  in `.gitmodules`, refusing unstaged edits to that file. Use `worktree add`, `list`, `move`, `repair`, `remove`, `prune`, `lock` and
  `unlock`. New worktrees support `--orphan`, tracking branches from
  remote refs, `--guess-remote` and `worktree.guessRemote`. Add, move and
  repair also accept `--relative-paths` and `--no-relative-paths`.
- **Submodules** support `init`, `add`, `sync`, `status`, `update` and
  `foreach` with a shell on PATH. Choose `--checkout`, `--merge` or
  `--rebase` during updates. Use `--remote` to follow a remote-tracking
  branch and `--no-fetch` to use the existing local ref. Use `clone --recurse-submodules`
  or `submodule update --init --recursive` for nested projects. Use `-j`
  or `submodule.fetchJobs` to clone independent modules in parallel.
  Updates can reconnect stored repositories after deinitialization. Checkout
  checks local edits before switching commits. Local transfers require
  explicit permission, for example `-c protocol.file.allow=always` for a
  trusted project.
- **Networking** — native `git://` over TCP, smart HTTP(S) over `rsurl` and SSH over
  `puressh` (password + public-key auth); client `fetch`/`clone`/`push`;
  server `upload-pack`/`receive-pack` plus a framework-agnostic smart-HTTP
  handler and a `git://` daemon. SSH resolves aliases, ordered `Include`
  files, `Match` conditions on hosts and users, final and canonical matching
  passes, identity path substitutions and `ProxyJump` chains from
  `~/.ssh/config`. The transport applies `CanonicalDomains` in order,
  with `CanonicalizeMaxDots`, `CanonicalizeFallbackLocal` and
  `CanonicalizeHostname always` for proxied connections. The text-only
  config parser skips DNS. `IdentitiesOnly yes` restricts the agent to
  configured or default identities. An `IdentityFile` can name a public
  key whose private key stays in the agent. Each jump checks its own host key. No shell commands
  are run from SSH configuration.
  The CLI uses configured `credential.helper` programs for HTTP Basic
  challenges, with URL-scoped settings, `credential.username` and
  `credential.useHttpPath`. It reports successful or refused credentials
  to the helpers. Use `credential fill`, `approve`, `reject` and
  `capability` for the line protocol. Noninteractive use requires
  helpers or an explicit credential. Library callers opt in via
  `HttpTransport::with_credential_callback` and `with_credential_result`.
  Smart HTTP fetches stream packs to disk,
  including shallow and filtered protocol v2 responses and HTTPS
  `packfile-uris`. Check all offloaded packs before publication. The client
  accepts up to 256 offloaded packs totaling at most 2 GiB per fetch.
  Push requests use a replayable body and spill to an anonymous file above
  `http.postBuffer` (1 MiB by default). This keeps the content length known
  and allows authentication retries without rebuilding a pack.
  The CLI and `HttpTransport::with_config` read URL-specific `http.proxy`,
  `http.extraHeader`, `http.userAgent`, `http.followRedirects`, `http.version`,
  `http.sslCAInfo` and `http.sslCAPath`. Set `http.sslCert` and `http.sslKey`
  for mutual TLS. Both default to PEM and accept DER with `http.sslCertType`
  and `http.sslKeyType`. Use `http.pinnedPubkey` with `sha256//` SPKI hashes,
  `http.sslCipherList` for cipher selection and `http.sslVersion` for a
  TLS 1.2 or 1.3 minimum. Certificate verification stays enabled.
  Set `http.cookieFile` to a Netscape cookie file to share cookies across
  requests. Set `http.saveCookies=true` to persist changes. The file must
  be a regular file or a new path in an existing directory. Concurrent
  edits abort the save. Cookies, custom headers and TLS settings stay on
  the original origin. With these settings, discovery only follows
  redirects within that origin.
  Set both `http.lowSpeedLimit` (bytes per second) and `http.lowSpeedTime`
  (seconds) to abort slow HTTP uploads and responses. The environment variables
  `GIT_HTTP_LOW_SPEED_LIMIT` and `GIT_HTTP_LOW_SPEED_TIME` take precedence.
  The client measures upload speed between successful writes, restarting
  on replay. Response windows exclude processing time between reads of
  streamed packs.
  A remote's proxy overrides the HTTP default. HTTPS proxies have separate
  `http.proxySSLCAInfo`, `http.proxySSLCert` and `http.proxySSLKey` settings.
  CGI and stateless RPC commands stream outgoing packs and stage incoming
  pushes on disk. CGI decompresses gzip bodies incrementally, checking
  both sizes and the trailer before accepting updates. Embedded servers
  can use `GzipBody`, `upload_pack_to`, `serve_v2_upload_pack_to` and
  `receive_pack_from` for streaming I/O.
  Build with `--features server` for the `upload-pack`, `receive-pack`,
  `http-backend` and `daemon` commands. The daemon defaults to
  `127.0.0.1:9418`, eight workers and read-only access. Set `--base-path`
  to the export directory and put a `git-daemon-export-ok` file in each
  exported git directory. Use `--export-all` only for a dedicated export
  root. `--enable=receive-pack` allows unauthenticated pushes.
  The CGI handler uses `GIT_PROJECT_ROOT` and the same marker unless
  `GIT_HTTP_EXPORT_ALL` is set. Pushes require the web server to provide
  `REMOTE_USER` unless `http.receivepack` overrides the default.
- **Signatures** — use `commit -S`, `commit-tree -S` and `tag -s` with
  `user.signingKey` and `gpg.format`. The CLI runs the configured OpenPGP,
  SSH or X.509 program. Check objects with `verify-commit`, `verify-tag`
  or `tag -v`. SSH checks use `gpg.ssh.allowedSignersFile`, the signature
  timestamp and optional `gpg.ssh.revocationFile`. The Rust library can
  use an explicit signer via `Repository::commit_snapshot_with_signer`.
  The optional `signing` feature supplies `SshSigningKey::sign_commit`
  and `sign_tag` using caller-supplied Ed25519 seeds, RSA keys (2048 bits
  or larger) or ECDSA keys on NIST P-256, P-384 and P-521. Native OpenPGP
  signing supports Ed25519. Both verifiers support all these key types.
  With `std`, check a verified SSH key against
  an OpenSSH allowed signers file using `SshSigner::is_allowed` with
  the principal and signature time. It supports plain keys, pattern
  lists, namespaces and validity windows. Enable `ssh` alongside `signing`
  for user certificates signed by trusted `cert-authority` keys.
  Parse binary OpenSSH KRLs or public key lists with
  `SshRevocationList::parse` and check them with
  `SshSigner::is_allowed_with_revocations`. Certificates with critical
  options are refused because the library cannot enforce login restrictions.
- **Windows checkouts** record file times in the index. Set
  `core.symlinks=true` to create native links with Developer Mode or
  the appropriate privilege. With `core.symlinks=false`, edits to link
  placeholders keep their original link mode in the index.
- **Merge programs** — configure `merge.<driver>.driver` and select it
  with the `merge` attribute or `merge.default`. The driver edits a private
  copy of our side (`%A`). A conflict retains the original index stages.
  For regular file conflicts run `mergetool -t <name>` with a configured
  `mergetool.<name>.cmd`. Pass `$LOCAL`, `$BASE`, `$REMOTE` and `$MERGED`
  as quoted shell variables. The tool edits a temporary result. Successful
  resolutions are staged together and keep `.orig` backups by default.
  For modify/delete conflicts, choose the working file or deletion.
  For symbolic links and submodules, choose the local or remote version.
  A gitlink choice stages a commit without modifying a nested checkout.
  Replacing a submodule directory with a file requires manual resolution.
  Configured commands can use shell pipelines and redirection. The
  driver receives placeholders such as `%P` as a single value.
- **Diff programs** — configure `diff.<driver>.textconv` for readable
  patches of binary files, including combined diffs. Set
  `diff.<driver>.cachetextconv=true` to reuse conversions of stored blobs
  across commands. Git and puregit share `refs/notes/textconv/<driver>`.
  Changing the command invalidates its cache. Edits in the working tree
  are always converted again. Use `--textconv` with `grep`, `cat-file` and
  `show` for individual blobs. Set `diff.<driver>.command`,
  `diff.external` or `GIT_EXTERNAL_DIFF` for external diffs. Launch
  a two-file viewer with `difftool -x <command>` or configure
  `difftool.<tool>.cmd` with `"$LOCAL"` and `"$REMOTE"`. Commands with
  shell syntax run through `sh`. File arguments are passed separately.
  Use `difftool -d` for a single comparison of two directories containing
  only changed paths. Tools receive temporary snapshots, including for
  worktree edits. Directory comparisons always use copies, and edits to
  them are discarded when the tool exits.
- **Content filters** — configure `filter.<driver>.clean`, `.smudge` or
  `.process` and select a driver with `.gitattributes`. Commands accept
  quoted arguments without shell expansion. One-shot commands accept
  `%f` for the path. Process filters negotiate version 2 and reuse the
  same child across files. Clone, checkout, switch and restore negotiate
  delayed smudging. Drivers can finish files in any order. Library users
  can opt in with `Repository::set_checkout_filter_factory`.
  Use `cat-file --filters` to preview checkout.
  The Rust library needs an explicit `Repository::set_filter_handler`
  for non-LFS drivers. A failed required filter stops conversion.
- **Git LFS** — pointer format, the local `.git/lfs/objects` store, clean/smudge
  filters wired into `add`/checkout, `.gitattributes` tracking, and the batch
  API + object transfer over HTTP — with a dependency-free JSON reader. The
  pointers it writes are byte-compatible with `git lfs`. Configure
  `lfs.extension.<name>.clean`, `.smudge` and `.priority` to transform
  objects. Each step is checked on the way back. Library extensions
  require an explicit filter handler. Use `lfs checkout [<path>...]` to
  expand unchanged pointers from local storage, `lfs pointer --file=<path>`
  to stream a file into a pointer, or `lfs pointer --check --strict --stdin`
  to check the canonical encoding.
  Use `lfs fetch [--dry-run] [remote [ref...]]` to fetch missing objects
  from selected snapshots (default `origin HEAD`). Downloads stream into
  the local store and are published only after size and SHA-256 checks.
  The working tree stays untouched. `lfs pull` batches missing objects
  and, like `lfs checkout`, streams large files without extensions to disk.
  Use `lfs push [--dry-run] <remote> <ref>...` to upload historical
  objects missing from remote-tracking history. Use `--all` to include
  all reachable versions, `--object-id` for local SHA-256 IDs, or
  `--stdin` to read one ref or ID per line. Uploads honor `lfs.pushurl`
  and `remote.<name>.lfspushurl`, check size and SHA-256 in temporary
  storage before each PUT and perform any requested verification POST.
  Run this command explicitly before publishing Git refs.
  The allocating `LfsClient::download` convenience method has a 2 GiB
  limit. Extension commands and ordinary Git checkout filters still work
  on complete files in memory.
  Use `lfs track --lockable <pattern>...` or `--not-lockable` to
  update lockability. On Unix, regular checkout and restore make
  lockable files read-only unless locked locally through puregit.
  Lock and unlock update write access through a file handle, preserving
  executable bits and refusing shared inodes. Disable this with
  `lfs.setlockablereadonly=false`. Git LFS hooks use their own lock cache
  and can change permissions after checkout.
  Use `lfs lock <path>`, `lfs locks`
  and `lfs unlock <path>` with an HTTP(S) endpoint. Listings support
  pagination, `--verify`, `--limit`, `--json` and path or ID filters.
  Select a remote with `--remote` or configure `lfs.url` or
  `remote.<name>.lfsurl`. On push, HTTP-enabled builds check other
  users' locks for outgoing commits when a local LFS store or an explicit
  endpoint is present. The default is advisory. Set
  `lfs.<endpoint>.locksverify=true` to refuse conflicting updates and
  failures to verify, or `false` to skip verification. The global
  `lfs.locksverify` is the fallback. `push --no-verify` skips this step.
- **`puregit` CLI** (a git-compatible front end) — `init`, `hash-object`, `cat-file`, `rev-parse`
  (full revision syntax), `add`, `rm`, `mv`, `ls-files`, `ls-tree`, `write-tree`, `commit`, `log`,
  `rev-list`, `cherry`, `range-diff`, `shortlog`, `check-mailmap`, `describe`, `name-rev`, `for-each-ref`, `show-ref`, `update-ref` (including transactions on stdin),
  `check-ref-format`, `symbolic-ref`, `show`, `replace`, `status`, `check-ignore`, `diff`, `diff-files`, `diff-index`, `diff-tree`, `merge`, `merge-base`, `branch`, `tag`,
  `checkout`/`switch`, `checkout-index`, `restore`, `reset`, `worktree`, `config`, `index-pack`, `pack-objects`, `unpack-objects`, `fsck`, `clone` (local, git://, HTTP(S), SSH). Output, exit codes
  and common error messages are checked side by side against real git
  (`tests/interop_cli*.rs`). `commit` supports amending, selected paths,
  author and date overrides, signoffs, files, stdin and a configurable editor.
  Editor commands accept quoted arguments without shell expansion.
  Query config keys with `config --get-regexp`, filter values by pattern
  or exact match and supply defaults for missing keys.
  `log`, `show` and `shortlog` resolve identities through `.mailmap`,
  `mailmap.blob` and `mailmap.file`. Use `shortlog -sne HEAD` for counts
  by contributor or `--group=trailer:Reviewed-by` to count reviewers.
  Compare patches with `cherry` or the `--cherry-mark`, `--cherry-pick`
  and `--cherry` options to `log` and `rev-list`. Rebase skips patches
  already applied upstream unless given `--reapply-cherry-picks`.
  Compare two versions of a series with `range-diff base old new`,
  `range-diff old...new` or two explicit ranges. Include merge commits
  with `--diff-merges=first-parent`, `--diff-merges=separate` or
  `--remerge-diff`. Use `--creation-factor` to adjust patch pairing.
  Export branches, ranges and tags with `fast-export`. Use `--all`
  for all refs, `--full-tree` to emit complete snapshots or `--no-data`
  when the destination already has the blobs. Use `--export-marks` and
  `--import-marks` for incremental transfers. Commit signatures are
  stripped by default. Select `--signed-commits=verbatim` to carry them
  through an unchanged history.
  Import Git object streams with `fast-import`. It handles counted and
  delimited binary data, inline content, marks files, branch and tag
  updates, notes, checkpoints, copies, renames and interactive queries.
  It writes loose objects and leaves the worktree and index untouched.
  `merge-file` merges three files or blob ids and returns the number of
  unresolved regions, capped at 127.
  `merge-tree` previews a merge without touching files or the index. It
  supports explicit bases, batch input and the older three-tree form.
  With `-z`, each message includes its type and all related paths.
  Choose Myers, minimal, patience or histogram diff with `--diff-algorithm`
  or `diff.algorithm`. Ignore whitespace changes, CRLF differences and blank
  lines, or join nearby hunks with `--inter-hunk-context`. Select function
  headings through `diff=rust`, `diff=python` and other language drivers or
  configure `diff.<driver>.xfuncname` and `funcname`. Use `--word-diff`
  (plain, porcelain or color), `--color-words` or `--word-diff-regex` for
  changes within lines. Patch and diffstat output accept `--color` and
  `--no-color`.
  `log` and `rev-list` share range, date, parent, author and message filters.
  `rev-list` can count, show parents and enumerate objects. `log` supports
  ASCII graphs, decorations, reverse output, topological and date ordering,
  and the short, full and fuller formats.
  `status` includes branch and upstream information with `-b`, raw NUL-delimited
  paths with `-z`, and detailed records with `--porcelain=v2`.
  Search tracked files, staged content, untracked files, blobs or historical
  trees using `grep`, with fixed strings, regular expressions and context.
  Follow renames with `--follow` and search changes with `-S` or `-G`.
  Branches and tags can be filtered by ancestry, sorted and formatted.
  `branch -m` moves the reflog and tracking configuration with the branch.

### Not supported

The main limits; the [roadmap](ROADMAP.md) has the complete list.

- **GSSAPI/Kerberos SSH auth** — there is no pure-Rust GSSAPI implementation
  (the same caveat as `rsurl`/`puressh`); key, password and ssh-agent auth work.
- **OpenPGP keyring management** — a deliberate non-goal: puregit verifies and
  creates signatures with a key the caller supplies, and keeps no keyring.

## Git compatibility tests

The platform CI runs the complete suite with each runner's Git version.
The [version matrix](.github/workflows/git-versions.yml) also checks disk
formats and selected CLI operations with Git 2.39 and 2.47 from Debian.
Older releases differ in some messages, interactive prompts and defaults.

## Usage

```rust
use puregit::{Repository, object::ObjectType};

let repo = Repository::init("/tmp/demo")?;
let id = repo.write_object(ObjectType::Blob, b"hello\n")?;
println!("{id}"); // ce013625030ba8dba906f756967f9e9ca394464a
let blob = repo.read_object(&id)?;
# Ok::<(), puregit::Error>(())
```

```console
$ git init demo && cd demo
$ printf 'hello\n' > a.txt
$ git add a.txt && git commit -m "first commit"
committed 9b2c8e…
$ git log

# clone a real repository over HTTPS (pure-Rust TLS, no C):
$ git clone https://github.com/octocat/Hello-World.git
Cloned into 'Hello-World' (HEAD 7fd1a60b)
```

## Features

| Feature   | Default | Description                                              |
|-----------|:-------:|----------------------------------------------------------|
| `std`     |   ✓     | Standard library: `StdFs`, `Repository`, worktree, I/O   |
| `client`  |   ✓     | Client-side porcelain/plumbing (local + fetch/push driver)|
| `server`  |         | `upload-pack` / `receive-pack` request handlers          |
| `http`    |         | Smart-HTTP(S) transport over `rsurl`                      |
| `ssh`     |         | SSH transport over `puressh`                             |
| `signing` |         | Native signature handling                                 |
| `ffi`     |         | C ABI for repositories, objects and local transfers       |

Build the `no_std` core with `--no-default-features` (an allocator is still
required). `--features full` turns on everything.

## C interface

Run `cargo rustc --lib --features ffi --crate-type cdylib` and use
[`include/puregit.h`](include/puregit.h). The API has its own calling
conventions and is incompatible with libgit2 binaries. It exposes object
and reference lookup, tree and index iteration, changed paths, status,
blob and tree writes, staging and commits. The default `client` feature
also permits fetching branches and pushing fast-forwards between local
repository handles. Push destinations must be bare. Callbacks borrow raw
path bytes for the duration of the call and may stop iteration early.

## License

Licensed under the [MIT License](LICENSE).

### Performance comparisons

Run `cargo build --release` followed by `python3 benchmarks/compare.py`.
The weekly comparison creates a temporary packed repository with 35,000
files, measures local clone, status, log, diff and a two-parent merge, and
checks the merged files, parents and work tree after each run. Pass
`--files`, `--commits` and `--samples` to change the workload. Times are
wall-clock medians on the same filesystem and are sensitive to cache state.

To compare large objects on Unix, run
`python3 benchmarks/streams.py target/release/puregit`. Supply several
builds for a before-and-after comparison. The benchmark measures staging,
loose and packed reads, pack creation and indexing with a compressible
64 MiB blob. Adjust `--mib` and `--samples` as needed. Peak memory includes
the process startup cost and can include the parent's memory before exec.

For a single edit in a wide directory, run
`python3 benchmarks/tree_diff.py target/release/puregit` on Unix. Pass
several builds to compare them against Git. The benchmark checks the
changed path, warms each executable, then reports median wall time and
peak resident memory in the platform's `wait4` units.
