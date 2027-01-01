# Changelog

All notable changes to this project are documented here. The format is based on
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and this project adheres
to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- Stream large plain and Git LFS files during staging. Hash and
  compress known-length blobs into temporary files before publishing.
  Skip reading regular file contents for intent-to-add.

- Compress and index large full pack entries in bounded memory.
  Load a large base into the delta cache only when another object uses it.

- Stream loose and packed objects with size and ID verification. Read
  metadata directly for `cat-file` queries and skip large non-pointer
  blobs when scanning for Git LFS objects.

- Upload outgoing LFS objects with `lfs push`, including dry runs,
  full history and explicit object IDs. Validate batch responses,
  stage and check large files, and honor server verification actions.

- Apply HTTP low-speed limits to Git and LFS uploads. Measure the
  response separately from the request body and reset progress on replay.

- Compute tree IDs from the index without writing any objects. Skip
  expanding HEAD for a matching index in status.

- Read Git v2 file-monitor tokens and dirty bitmaps. Use an explicit
  hook or library callback to skip clean tracked files in status.

- Cache untracked names per worktree on Unix when requested. Skip
  inserting tracked files into the untracked set on every platform.

- Sign pushes with the configured signing program or a library callback.
  Encode and parse Git push certificates in the alloc-only core.
  Verify incoming certificates, bind them to the repository, nonce, ref
  updates and push options, and expose them to receive hooks.

- Seek individual reflogs through reftable indexes. Avoid walking every
  ref for log-only updates. Benchmark indexed log reads each week.

- Migrate between files and reftable storage with checked staging and
  rollback. Keep annotated tag targets, symbolic refs, root refs and
  reflogs. Add dry runs, optional reflog omission and the refs list,
  exists and optimize commands.

- Create and compact linked-worktree reftables, access qualified refs
  and reflogs, and check transactions across private and shared stacks.

- Honor Git low-speed settings for HTTP responses, including streamed
  packs, bundles, LFS transfers and dumb HTTP.

- Use URL-scoped Netscape cookie files for HTTP and LFS. Persist changes
  on request, including session cookies, with checked atomic writes.

- Track lockable LFS files and update generated rules in place. Apply
  read-only checkout modes on Unix, remember locally acquired locks and
  update access on lock or unlock without following links.

- Verify LFS locks across outgoing commits before pushing. Check all
  pages, skip unchanged subtrees, and honor per-endpoint and global
  `locksverify` settings. Avoid an ancestry walk for a single new commit.

- Add `credential fill`, `approve`, `reject` and `capability`. Support
  ordered, URL-scoped helpers and reset entries, credential expiry and
  state. Smart HTTP Basic challenges consult configured helpers once
  and report authentication success or rejection.

- Support shell snippets in configured diff and merge tools, textconv
  commands and external drivers. Pass paths and labels separately from
  command text. Preserve temporary snapshots and exit status handling.

- Verify SSH user certificate signatures and check CA trust, principals,
  validity and namespaces with `signing` and `ssh`. Check OpenSSH binary
  revocation lists and plain key files with `SshRevocationList`.

- Resolve SSH canonical domains before the final configuration pass.
  Respect proxy routing, dot limits and local fallback. Select agent
  identities by public key for `IdentitiesOnly` and avoid duplicate offers.

- Stream large plain and LFS file comparisons for status, diffs and
  index refresh, including same-second checks when publishing an index.
  Add `hash::hash_object_reader` for SHA-1 and SHA-256. Process multiple
  `hash-object` inputs one at a time and stream large unfiltered blobs.

- Batch missing LFS objects for pull. Stream large objects into worktree
  files during LFS pull and checkout, checking size and SHA-256 while
  copying. Recheck the pointer before publishing to preserve local edits.

- Sign commits, tags and arbitrary Git SSH payloads with caller-supplied
  Ed25519, RSA or NIST ECDSA keys, including in no_std builds.

- Resolve previous checkouts with `@{-n}` in revisions, including suffixes
  and paths. Accept `-` in `switch`, `checkout` and `merge`. Read numeric
  reflog selectors from the end without allocating a separate line index.

- Negotiate delayed filter checkout in protocol v2. Accept multiple
  rounds of available blobs and validate each path against the outstanding
  requests for its driver. Check clone ownership before starting filters.

- Resolve modify/delete, symbolic link and submodule conflicts with
  `mergetool`. Keep nested checkouts intact and record undo stages.

- Share Git's persistent textconv caches for stored blobs and apply
  configured converters to combined diffs of merges and conflicts.

- Run a single directory viewer with `difftool --dir-diff`. Isolate both
  snapshots from the originals and clean up after failed tools.

- Fetch missing LFS objects in batches across selected revisions. Stream
  verified downloads to disk with `LfsClient::download_to` and limit
  JSON response sizes for both transfers and lock operations.

- Create, list, verify and release Git LFS locks over HTTP(S). Add
  paginated queries, JSON output and selection by path or ID. Use scoped
  HTTP configuration for LFS transfers and explicit LFS endpoints.

- Stream cat-file responses before EOF. Add batch command mode, explicit
  flush, NUL framing, object filters and physical object enumeration.
  Skip inflation for name-only queries over all objects.

- Batch missing blobs for selected archive entries, grep, blame copy
  candidates and pickaxe searches. Keep quiet searches lazy and exclude
  ignored archive entries from downloads.

- Check partial clones offline in `fsck`, `gc` and `prune`. Recognize
  promised dependencies from marked packs and keep protecting local
  objects when history has unrelated missing or damaged objects.

- Re-evaluate SSH host rules for final and canonical matches. Expand
  more OpenSSH tokens and environment variables. Try multiple identity
  files in order and honor explicit suppression of default identities.

- Verify Git SSH signatures from RSA and NIST ECDSA keys natively, including
  in no_std builds. Add OpenSSH allowed signer checks for plain keys with
  principal patterns, namespaces and validity dates.

- Support client certificates, SHA-256 public key pins, cipher selection
  and minimum TLS versions on smart HTTP requests. Configure HTTPS proxy
  certificates separately. Keep origin-specific settings on their host.

- Avoid allocating keys for configuration reads. List unique subsections
  in insertion order with a set to avoid quadratic comparisons. Include
  configuration and reftable lookups in the weekly benchmarks.

- Apply Git LFS extensions in priority order and verify each intermediate
  digest on checkout. Add local `lfs checkout`, streaming `lfs pointer`
  creation and strict pointer checks. Skip large materialized files during
  pull and avoid hashing untransformed files twice during staging.

- Reuse creation tokens from explicit bundle lists on fetch. Skip already
  installed bundles and retry unavailable updates on later fetches. Keep
  the previous token if a download fails.

- Discover advertised bundles during smart HTTP clones with
  `transfer.bundleURI`. Serve the protocol v2 `bundle-uri` command when
  `uploadpack.advertiseBundleURIs` is enabled.

- Seed partial clones with matching filtered bundles. Check the remaining
  graph before publishing a promisor pack. Follow nested bundle lists with
  shared request limits and resolve prerequisites between lists.

- Compact similarly sized reftables during updates. Retain deletion
  records when older tables remain and retire obsolete files only after
  publishing the verified replacement.

- Seek individual references through Git and puregit reftable indexes.
  Read only the candidate blocks in larger files and binary search their
  restart keys. Stop at the most recent update or deletion.

- Split large reftable transactions across unaligned blocks and write
  multi-level indexes for refs and compressed reflogs.

- Resolve ordered SSH config includes, host and user conditions, quoted
  paths and common percent substitutions. Support bracketed IPv6 in SSH
  URLs and connect through independently verified `ProxyJump` hosts.

- Store, drop and clear stashes in reftable repositories with atomic ref
  and log changes. Apply the same age, reachability and dry-run rules to
  reftable and file reflogs during expiry.

- Compact reftable stacks with `pack-refs`. Verify the new table against
  the live records before replacing the list. Preserve raw reflog messages,
  peeled tags and transaction numbers.

- Read and write SHA-1 and SHA-256 reftable repositories. Include
  compressed reflogs in history queries and maintenance roots, handle
  symbolic refs and deletions and publish checked ref batches through
  the stack lock. Support reftable init, clone and atomic pushes.

- Seed clones with `--bundle-uri` from local or HTTP(S) bundles and
  v1 lists. Check connectivity before publishing a pack, accept incremental
  bundles in dependency order and fall back to the origin on failure.

- Retrieve missing history objects from promisor remotes, including
  fallback mirrors. Batch checkout, restore and patch reads. Add
  `--no-lazy-fetch`, honor `GIT_NO_LAZY_FETCH` and retain configured fetch
  filters. Library users can opt in with a serialized Rust callback.

- Compare trees in path order with `walk::visit_tree_changes`. Skip
  identical subtrees, borrow entry names from the tree payload and allow
  callbacks to prune or end the walk. Share the implementation between
  the CLI, Rust and C API. Add a wide-directory benchmark.

- Ship a C header and extend the C API with tree, index, diff, status
  and remote iteration, staging, blob and tree writes, commits and local
  fetch and push. Honor the bare flag and preserve existing repositories
  on repeated initialization.

- Check Git 2.39 and 2.47 in CI alongside the platform Git versions.
  Cover disk formats, archives, bundles, notes, filters, signatures,
  drivers, objects, commits and restore operations.

- Select low-level merge drivers with attributes or `merge.default`.
  Resolve file conflicts with configured `mergetool` commands. Keep
  private snapshots and check for concurrent edits before publication.
  Avoid spawning writer threads when a driver reads only files.

- Show converted patches with textconv drivers, search converted files
  and view converted blobs. Run configured diff commands and two-file
  viewers with `difftool`. Keep raw file sizes for binary statistics.

- Write Windows creation and modification timestamps into index entries.
  Honor `core.symlinks` for checkouts, including opt-in native links on
  Windows. Keep symlink mode when staging edits to plain-file placeholders.

- Apply one-shot clean and smudge filters and long-running v2 filter
  processes during conversion. Add a Rust callback and CLI `cat-file
  --filters`. Skip unchanged files in `checkout-index` without overwriting
  local edits.

- Sign commits, commit trees and tags with configured OpenPGP, SSH or
  X.509 programs. Verify original object bytes, respect SSH signer validity
  and revocation, and use the SHA-256 signature header where applicable.
  Offer an opt-in Rust signing callback before publishing a commit.

- Color status, branches, grep matches and decorated commit headers.
  Support pretty format color directives and Git config color queries.

- Expand quoted and nested Git aliases, detect cycles and pass shell
  aliases their original arguments and directory prefix. Page terminal
  output using global flags, environment and per-command configuration.

- Send shallow boundaries with pushes. Honor `receive.shallowUpdate`,
  lock new boundaries during publication and preserve complete history.

- Stream local pushes directly into the receiver's staged pack and
  enforce `receive.maxInputSize` while writing. Skip inflating file
  contents during reachability walks. Compare peak memory and elapsed
  time across builds with `benchmarks/push.py`.

- Run receive hooks for CLI pushes and pack services. Pass incoming
  objects to checks in quarantine and keep rejected transactions private.
  Support push options in the CLI, protocol and opt-in Rust callbacks.

- Report per-ref fetch, pull and push results, including dry runs,
  `--porcelain`, forced updates, pruning and rejection reasons. Support
  `fetch --atomic`, batch packed-ref deletions and let non-atomic pushes
  proceed on branches unaffected by a rejection.

- Stream protocol v2 fetches with `packfile-uris`. Check each downloaded
  pack against its advertised hash, allow inline deltas to use downloaded
  bases and discard the staged files if validation fails.

- Stream gzip request bodies in `http-backend`. Check compressed and
  expanded sizes and reject invalid trailers before updating refs,
  including deletion-only requests. Expose `server::http::GzipBody`.

- Bound smart HTTP push buffering with `http.postBuffer`. Send large packs
  from anonymous temporary storage and reuse them for authentication
  challenges and interrupted push recovery.

- Support additional working-tree encodings and `core.checkRoundtripEncoding`.
  Decode non-UTF-8 commit metadata and mail headers. Preserve the original
  buffer for unchanged ASCII and avoid duplicate diagnostics during staging.

- Run client hooks from the CLI, including `hook run`, `core.hooksPath`,
  `--no-verify` and post-rewrite notifications. Let pre-commit inspect
  and change a proposed index, and keep rejected merges resumable.
  Avoid reading the index twice for ordinary commits.

- Export history with `fast-export`, including path filtering, reference
  mapping, marks, parent links, tags and signature handling. Keep newly
  created children when a directory replaces a file in a stream.

- Import Git history with `fast-import`, including incremental marks,
  notes, annotated tags and live queries. Check expected branch tips and
  prepare reference updates together. Edit trees incrementally with
  `tree_builder::TreeEditor`. Accept combined flags such as `ls-tree -rz`.

- Share remembered conflict resolutions with Git through `rerere`.
  Handle reversed sides, different contexts, multiple resolutions, custom
  marker widths, linked worktrees and optional automatic staging. Expose
  conflict normalization and replay in the core library.

- Retain conflict stages when staging resolutions. Inspect the saved
  stages with `ls-files --resolve-undo` and restore or clear them with
  `update-index --unresolve` or `--clear-resolve-undo`.

- Compare patch series with `range-diff`. Match identical changes before
  computing edit costs, then find a minimum-cost assignment for the
  remaining patches. Include notes, merge resolutions, word changes and
  dual-color output.

- Reuse deinitialized submodule repositories without downloading objects
  again. Clone independent modules in parallel with `-j` and support
  `clone --remote-submodules`. Use the available CPU count for `-j0`.

- Integrate local submodule work with `update --merge` or `--rebase`.
  Support `--remote`, named and inherited branches and local overrides.

- Report related paths and machine-readable types for rename and
  directory conflicts in `merge-tree -z` and `TreeMerge::message_details`.

- Preserve branch structure with `rebase -r` and `pull --rebase=merges`.
  Support both cousin modes, interactive merge instructions, three-parent
  merges and resuming a conflicted merge in either tool.

- Label commits and reset to labels in interactive rebases. Update
  branches with `update-ref`, `--update-refs` or `rebase.updateRefs`.
  Check expected tips and other worktrees before publishing changes.

- Run interactive rebase commands with `exec` and `rebase -x`. Schedule
  commands after autosquash groups, pause for worktree edits and share
  failed-command recovery with Git.

- Find moved or copied lines with `blame -M` and repeated `-C`. Skip
  comparisons with unrelated files and allow custom score thresholds.

- Skip selected revisions during blame. Match reformatted lines using
  character pairs and support ignore files and attribution markers.

- Trace surviving lines forward through history with `blame --reverse`,
  including renames, merge branches and first-parent ranges.

- Merge notes by annotated object, including fast-forwards, manual
  three-way resolution, ours, theirs, union and sorted unique lines.
  Git and puregit can complete each other's stopped notes merges.

- Rewrite selected notes after amend and rebase, including autosquash
  and conflict continuation. Reuse existing blobs for copies and prepare
  notes reference updates together before publishing.

- Configure individual object and reference diagnostics with `fsck.<id>`
  and ignore known format issues with `fsck.skipList`. Add strict and
  connectivity checks, root and tag reports, unreachable listings and
  recovery of dangling objects. Keep maintenance checks independent.

- Build trees in one pass over sorted index entries. Avoid recursive
  directory copies and temporary names during tree sorting. Handle
  `write-tree --prefix`, `--missing-ok` and missing-object diagnostics.

- Read and update Git split indexes with additions, replacements and
  deletions. Check base identities and bitmap bounds, preserve conflict
  stages and include alternate indexes in maintenance without rereading
  the default index.

- Read and write sparse indexes in SHA-1 and SHA-256 repositories.
  Reuse excluded tree IDs in `write-tree`, `ls-files --sparse` and
  `status` when the directory is absent and unchanged.

- Select files and directories with `sparse-checkout`. Manage worktree-local
  rules, protect modified files during updates and keep omitted files
  tracked across switches, status checks and staging.

- Stage files and review diffs with the `add -i` menu. Revert selected
  index entries by reusing their original object IDs.

- Stash selected hunks with `stash -p` and restore changes interactively from
  explicit tree snapshots to the index and worktree. Share rollback and
  preimage checks with `apply` and reuse the loaded content for hunk display.

- Merge divergent file contents and concurrent additions with `apply -3`
  and `am -3`. Store conflicts as separate index stages. Avoid inflating
  index blobs when the worktree provides the preimage.

- Add `apply --reject` and `patch::apply_with_rejects`. Restrict offset searches
  to the remaining input and avoid counting lines when trailing context
  already bounds the patch.

- Import mail series with `am`, including sign-offs, date options and
  conflict recovery. Check the index under lock and save worktree-local
  state that Git can resume. Roll back checkout edits on index publication
  errors in `apply`.

- Split mbox and mboxrd streams with `mailsplit` and decode mail headers,
  messages and patches with `mailinfo`. Accept RFC 2822 author dates.

- Export patch series with `format-patch`, including UTF-8 mail headers,
  revision ranges, numbered files, sign-offs, diffstats and binary patches.
  Add exclusive file creation to `WorkDir`.

- Apply text and binary patches to the worktree, index or both. Add path
  and preimage checks, summary and stats modes, reverse application, and
  rollback of earlier worktree writes on a later failure.

- Emit reversible binary patches with `diff --binary`. Add base85, bounded
  zlib decoding, literals and pack deltas to the patch library.

- Stage, unstage, commit and discard selected text hunks interactively.
  Keep the index locked until publication and recheck worktree content
  before discarding edits. Add unified hunk parsing and application to
  the core library.

- Search a history with `bisect` and rank test candidates with `rev-list`.
  Support shared search state with Git, automated runs, custom terms,
  skipped commits, path limits, log replay and checkout-free searches.

- Trace lines with `blame` and `annotate`. Follow renames and merge parents,
  handle checkout changes, line ranges and mailmaps, and use commit-graph
  filters to bypass unchanged history.

- Render word-level patches, including porcelain, custom word expressions
  and color output. Honor `diff.wordRegex` and per-driver settings.

- Compare lines with `-w`, `-b`, `--ignore-space-at-eol`, `--ignore-cr-at-eol`
  and `--ignore-blank-lines`. Add inter-hunk context, driver-specific headings
  and a public byte sequence edit script API.

- Read and edit notes histories with `Notes` and the `notes` command.
  Protect concurrent updates, preserve unrelated tree entries and display
  selected notes in `log`, `show` and `%N` formats.

- Stream tar, gzip and ZIP exports with `archive`, including path selection,
  prefixes, extra files, export attributes, mode bits, symlinks, long
  tar names and commit metadata. Add `get-tar-commit-id`.

- Create, inspect, verify and import v2 and v3 Git bundles. Stream local
  bundle clones and fetches, checking prerequisite commits before receiving
  data and object connectivity before updating references.

- Parse, unfold, insert and replace commit trailers with `interpret-trailers`
  and `commit --trailer`. Support configured keys, positions, separators,
  duplicate handling and atomic in-place edits.

- Report Git variables with `var` inside and outside repositories.
  Add `count-objects`, including packed duplicates, garbage in local and
  alternate pack directories, and human-readable sizes.

- Update the index atomically with `update-index`, including staged
  conflicts from `--index-info`, raw NUL-delimited paths, metadata refresh
  and index versions. Add `ls-files -t`, `-v`, `-u` and `--deduplicate`.

- Implement `diff-files` and `diff-index`, NUL-terminated diff formats,
  `--abbrev` and `--full-index`. Reuse a single index snapshot and
  skip rereading unchanged files in reporting commands.

- Add `clone --recurse-submodules`, `submodule add`, `init`, `status`, `sync`,
  `foreach` and checkout-based `update`. Check module names, worktree paths,
  repository ownership, update strategies and allowed transports before use.

- Handle global `-C`, `-c`, `--config-env`, `--bare`, `--git-dir` and
  `--work-tree` options before dispatching commands.

- Move registered submodules and their parent directories with `mv`.
  Reconnect submodules when their parent repository moves. Acquire the
  index lock before moving files and check submodule links and config
  locks before renaming directories.

- Move an existing repository with `init --separate-git-dir`, including
  repeated moves and linked worktrees. Check the destination and lock
  the gitfiles before relocating the repository.

- Move linked worktrees on the same filesystem and repair links after
  relocating a worktree or its main repository. Support relative gitfiles
  on add, move and repair, including `worktree.useRelativePaths`.

- Create orphan and remote-tracking branches in linked worktrees.
  Support configuration queries by key and value pattern, fixed values
  and defaults, and preserve key insertion order during grouped edits.

- Apply HTTP configuration by URL and remote. Support proxy overrides,
  repeated extra headers and resets, user agent, protocol version, initial
  redirects and custom CA paths for smart and dumb HTTP.

- Stream stateless fetch results and incoming pushes in `http-backend`,
  `upload-pack` and `receive-pack`. Check HTTP body lengths before
  updating any reference, including deletion-only pushes.

- Stream single-pack smart HTTP fetches and clones through the on-disk
  indexer, including v2 packfile sections. Avoid an extra copy of every
  HTTP POST body on the first attempt.

- Write and read Git's version 1 and 2 changed-path Bloom filters.
  Skip first-parent tree comparisons when a filter rules out a change
  to a literal file or directory in a path-limited history walk.

- Build generation v2 commit graphs in one traversal of parent links.
  Read and write split chains, verify against commit objects, and accelerate
  revision counts and range exclusions. Distinguish `--since` from
  `--since-as-filter` on histories with skewed clocks.

- Compare equivalent patches with `cherry`, `log` and `rev-list`, including
  side markers, counts and the `%m` format. Skip upstream changes during
  rebase and preserve originally empty commits in the rebase plan.

- Summarize contributor activity with `shortlog`, including trailer and
  format groups, and resolve canonical identities with `check-mailmap`.
  Support mailmap rules and pretty placeholders in `log` and `show`.

- Name commits with `describe` and `name-rev`, including annotated and
  lightweight tags, pattern selection, merge-parent paths, dirty markers
  and annotation of object ids on stdin.

- Write incremental multi-pack-index chains, verify pack offsets and
  refresh indexes before GC retires packs. Merge sorted indexes in one
  pass and use the multi-pack index to guide object lookups.

- Generate and expire Git cruft packs with per-object timestamps, including
  reading existing SHA-1 and SHA-256 `.mtimes` files. Support `gc --cruft`,
  `--no-cruft`, `gc.cruftPacks` and `repack --cruft --cruft-expiration`.
  Check input pack checksums without loading whole packs into memory.

- Stream outgoing packs for TCP and SSH pushes, server fetch responses
  including protocol v2, and `pack-objects --stdout`. Repack incrementally
  during maintenance and when accepting only part of a push.

- Stage incoming daemon and SSH pushes on disk until hooks and policy
  checks finish. Read fragmented pack frames incrementally, without
  repeatedly inflating a growing prefix while waiting for the trailer.

- Stream fetches and clones over TCP and SSH to disk as packets arrive,
  with support for raw and multiplexed packs, shallow boundaries and
  partial clone backfills.

- Index seekable files and stream `index-pack --stdin` into the repository
  with checksum verification, thin-pack completion and temporary file
  cleanup. Library users can call `Repository::ingest_fetch_stream` for
  a single incoming pack.

- Read large packfiles on demand. Opening an existing repository reads
  pack headers, indexes and trailers, and keeps handles for random reads.
  Memory-backed filesystems retain their previous behaviour.

- Bound the cache of expanded delta bases during pack indexing and
  verification. Keep large pushes compressed in quarantine and read
  proposed objects on demand, including from update hooks.

- Native `git://` client over TCP with protocol v0/v1, IPv6 and explicit
  ports. Read advertisements once on SSH and native connections, avoiding
  repeated decoding and a second copy of the advertisement.

- Pack service commands, a smart HTTP CGI backend with bounded gzip
  decoding and a concurrent `git://` daemon under the server feature.
  The daemon serves pushes only when enabled explicitly. `Daemon::serve`
  now requires a `Sync` resolver. Use `serve_concurrent` to set the worker
  count and authorize individual services.

- Follow annotated tags during network fetch and single-branch clone.
  Preserve symbolic HEAD and peeled targets for `ls-remote`. The public
  `RefAdvertisement` struct now has a `peeled` map. Callers constructing
  it directly can use `peeled: Default::default()` for an empty map.

- `pull --rebase`, interactive pull and autostash. Respect branch and pull
  settings, require an integration policy for divergent branches, and use
  the previous tracking tip when rebasing after an upstream rewrite.

- Interactive rebase, `--edit-todo`, sequence editors and autosquash.
  Reuse the unchanged prefix of an interactive sequence in one checkout.
  Resume after editor failures or conflicts while folding commits together.

- Rebase with `--onto`, autostash, signoffs, empty commit handling and
  conflict preferences. Continue, skip, abort or quit across Git and puregit
  invocations. Show rebase progress, upcoming commands and hints in `status`.

- `merge --autostash` and `merge.autoStash` with recovery on abort, quit
  and conflicts. Protect paused sequences and their original staged trees
  during garbage collection, even with `--prune=now`.

- Git-compatible stash commits, shared reflog management and three-way
  restoration. Include untracked files, preserve staged changes and retain
  the stash on conflicts or failed writes.

- `clean` with dry runs, pathspecs, exclusions, ignore modes and protection
  for tracked paths and nested repositories.

- `cherry-pick`, `revert` and an on-disk sequencer interoperable with Git.
  Preserve original authors, conflict stages and prepared messages across
  invocations. Restore pre-existing staged changes when aborting a multi-commit
  `--no-commit` sequence.

- `reset --merge` with local change checks. Acquire the index lock before
  checkout edits files and finish the index update before moving a reset ref.

- `check-attr` with `--all`, `--stdin`, `-z`, `--cached` and `--source`.
  Query multiple attributes in one pass and skip unrelated subtrees.

- `merge-tree` and `Repository::merge_histories` for computing merged trees
  without moving refs or updating the checkout. Report conflicted stages,
  accept batches on stdin and support explicit base trees.

- `merge-file` with explicit labels, conflict styles, union and side choices,
  object ids and atomic file replacement through `WorkDir`.

- Patience and histogram diff for patches and line counts, with a shared
  algorithm setting for three-way file merges.

- Multi-branch octopus merges with redundant parent removal, resumable
  merge state and intermediate conflict checks. Find merge bases across
  multiple tips and avoid reading shared commit history repeatedly.

- Merge strategies `-s ours`, `-Xours` and `-Xtheirs`, signoffs, squash merges
  and conflict counts in the three-way file merger.

- Skip unchanged regular-file contents during Unix status reporting when
  index and file timestamps, ownership, inode, size and mode agree. Read
  index metadata and bytes through the same handle and avoid duplicating
  index path buffers.

- `status -b`, `-z` and `--porcelain=v2` with upstream comparisons, conflict
  stages, rename scores and submodule state. Status reports retain the modes
  and ids already available during comparison.

- `grep` across working files, index entries and trees. Support context,
  line and column numbers, filename and count modes, NUL delimiters, binary
  handling and multiple byte-oriented search patterns.

- Render ASCII history graphs, select topological, date or author-date order,
  and list child commits with `rev-list --children`.

- Follow files across renames with `log --follow`. Search for changed lines
  with `-G` or a change in occurrence counts with `-S`, including regular
  expressions, matching paths and whole changesets.

- `rev-list`, revision ranges, negative tips, history filters, decorations and
  additional pretty formats. Respect shallow boundaries even with borrowed
  parent objects. Buffer history output and skip reading queued parents twice.

- Reference plumbing, batch transactions and ref name validation. Filter,
  sort and format branches and tags, list remote branches, show verbose
  branch details and rename branches with their tracking settings.

- Match per-ref reflog expiry policies in GC and `reflog expire`, including
  dry runs and unreachable-only expiry. Avoid traversing trees and blobs when
  testing reflog reachability.

- Iterative tree traversal with cycle checks for replacements. Clones record
  file metadata while checking out and avoid a separate read-tree pass.

- Clone options for branches and tags, single-branch and mirror layouts,
  shallow and filtered transfers, shared objects, reference repositories and
  skipping checkout. Store promisor packs and backfill without thin bases.

- Fetch selected refs, prune stale tracking refs, merge via `pull`, resolve
  upstream expressions, and push multiple updates with atomic and lease
  checks. Reuse a single traversal of remote history during pack creation.

- `remote`, `branch --set-upstream-to` and `ls-remote` with URL rewriting,
  shared local transport and refspec mapping in both directions.

- Configuration scopes, file editing, listing, source attribution and repeated
  keys. Read command-scope settings from `GIT_CONFIG_COUNT` and follow
  `hasconfig:remote.*.url` includes. Preserve unrelated text and file modes.
- Match anchored ignore patterns without allocating a full match matrix.

- `commit --amend`, `--reset-author`, `--author`, `--date`, `-s`, `-F`,
  editor messages, partial commits and `--include`. Failed editing leaves
  the original index intact.

- Batch staging for `add` and `commit -a`, with one conversion setup and
  index write per batch. Index writers respect Git's exclusive lock file.

- `restore`, `checkout-index` and the path forms of `checkout` and `reset`,
  with staging, conflict stages and work tree conversion.

- Shell completion for zsh and fish. Split CLI commands into modules under
  `src/bin`, keeping shared formatting and revision handling in `git.rs`.

- Full repacks, `pack-refs`, reflog expiry, automatic GC and a grace period
  for unreachable objects. Detect packed dangling tips, support `prune -n`
  and verify pack/index offsets and checksums before retiring old packs.

- Receive pushes into quarantine. Update hooks can inspect proposed objects
  without publishing them. Accepted packs are visible without reloading the store.

- Keep large fetches packed, verify checksums, resolve forward delta references
  and complete thin packs. Add `index-pack` and `pack-objects` commands.

- Read version 1 pack indexes. Use the fanout table for both index versions,
  decode each zlib stream once and reuse compcol's CRC-32 implementation.

- `replace` can list, create, change and delete replacements and graft commits.
  History honours `refs/replace`, `info/grafts`, `core.useReplaceRefs` and
  `GIT_NO_REPLACE_OBJECTS`. Packing, transfers and fsck use physical objects.

### Fixed

- Follow nested and environment object alternates, including abbreviated ids.
  Reuse open pack indexes and binary search for unique abbreviations.

## [0.0.4](https://github.com/KarpelesLab/puregit/compare/v0.0.3...v0.0.4) - 2026-12-31

### Added

- *(merge)* follow directories the other side renamed, as git
- *(refs)* compare-and-swap updates and deletions under git's locks
- *(walk)* check that new ref tips are fully connected
- *(cli)* git's repository discovery, worktree commands and rev-parse paths
- identities, local time zones, any file name and submodule status, as git
- *(rename)* copy detection
- *(diff)* git's choice of hunks in linear space; byte-exact output
- *(cli)* merge, commit, checkout and reset around a merge in progress, as git
- *(merge)* start_merge, merges in progress, renames and several merge bases
- *(diff)* merge3_with, a line merge that matches git's
- *(cli)* pathspecs in add, rm, ls-files and status; add and mv options; <rev>:./path
- *(repository)* mv_all, moving directories and several paths at once
- pathspec module, gitglossary(7) pathspecs with globs and magic
- *(config)* one lookup through system, user and repository files
- *(ignore)* case-insensitive matching for ignore and attribute patterns
- *(checkout)* Repository::work_tree_changes, the work tree as staging would record it
- *(diff)* combined diffs of several parents, as git shows for merges
- *(cli)* print status as git does, renames and long format included
- *(status)* status_with reports renames, type changes and conflicts
- *(rename)* reusable rename detection matching git's pairs and percentages
- *(worktree_fs)* race-free work-tree access via toctou

### Fixed

- *(index)* keep any edit in the second of the index visible
- *(cli)* branch and tag changes never overwrite a concurrent update
- *(server)* hide refs from fetches and check what a client asks for
- *(client)* show the server's ERR line when a fetch is refused
- *(server)* make receive-pack as safe as git's
- *(client)* report a push without a status for its ref as failed
- *(cli)* git 2.56 wording for mv onto a file used as a directory
- *(repository)* linked worktrees, submodules and separate git directories
- *(index)* keep an edit made in the same clock tick visible
- *(cli)* log of a path, renames and git's output formats in diff, show and log
- accept names with backslashes and colons on Unix, as git does
- *(config)* identity, upstream and advice honour the user's global config
- *(status)* compare an intent-to-add LFS file by its pointer
- *(lfs)* leave pointers alone in the clean filter, expand only tracked ones
- *(cli)* cwd-relative paths, diff of a commit against the work tree, combined diffs
- *(status)* compare LFS files by their pointer
- *(lfs)* compare work-tree files after the clean filter, smudge by attribute
- checkout and merge never destroy local work
- *(lfs)* match .gitattributes the way git does
- *(ignore)* POSIX classes, malformed patterns and star runs as git matches them
- *(repository)* race-free work-tree access via WorkDir
- *(cli)* route work-tree file access through WorkDir
- *(status)* compare index entries via the race-free WorkDir

### Other

- *(interop)* work around a hang of Git for Windows pushing over git://
- README lists what works now and what does not
- *(interop)* more patience with slow CI machines
- *(interop)* merges with renamed directories against git
- *(interop)* what Git for Windows does differently; report every failed case
- require an oscall with account lookups
- *(interop)* accept git 2.56 wording and git-lfs CRLF; run every test binary
- *(lfs)* interop for pointers, ignoreCase and configuration layers
- *(status)* share the LFS-aware comparison; interop tests for status
- remove the completed ROADMAP, refresh stale module docs
- *(worktree)* drop link_target_bytes, now unused
- *(worktree)* race-free checkout via WorkDir

## [0.0.3](https://github.com/KarpelesLab/puregit/compare/v0.0.2...v0.0.3) - 2026-12-30

### Added

- *(cli)* add check-ignore
- *(ignore)* directory matching, nested .gitignore, core.excludesFile

### Fixed

- *(status)* race-free work-tree walk via toctou
- *(http)* accept a bannered v2 advertisement (GitHub, GitLab)

### Other

- *(interop)* keep the harness lock in step with puregit

## [0.0.2](https://github.com/KarpelesLab/puregit/compare/v0.0.1...v0.0.2) - 2026-10-18

### Fixed

- *(transport)* retry reads/requests interrupted by a signal (EINTR)
- *(client)* clone writes the index; filter cap; HTTP v2 push/sha256/deepen
- *(server)* git-compatible upload-pack negotiation, shallow, include-tag, atomic
- *(protocol)* parse v1/peeled adverts, deepen-since/not/relative, v2 unshallow
- *(cli)* keep Windows separators in a local clone's origin URL
- *(init)* write core.symlinks=false off Unix
- *(config)* read and write git's value quoting and escapes
- *(cli)* make the puregit CLI output and exit codes git-compatible
- *(diff)* emit git's hunk header ranges
- *(worktree)* checkout/reset --hard/merge keep index and work tree in sync
- *(status,add)* stage symlinks as links, compare modes, honor intent-to-add
- *(commit-graph)* git's generation/date bit layout and octopus EDGE parents
- *(walk)* pick the best merge base and walk history in git's date order
- *(index)* read/write v4, keep extended flags, honor skipHash, drop stale cache-tree
- *(pack)* resolve delta chains iteratively and accept git's deep chains

### Other

- *(interop)* faster fixtures, no TCP half-close, skip git daemon client on Windows
- *(interop)* wire-protocol interop against the real git CLI
- *(interop)* model symlinks the Git for Windows way off Unix
- exclude interop/ from the published package
- run the libgit2 interop harness on Linux, macOS and Windows
- *(interop)* libgit2 interop harness in interop/libgit2
- *(interop)* CLI parity tests against the real git binary
- *(interop)* on-disk format interop against the real git CLI, both directions
- require git for interop tests
- relicense under MIT only
- add CI, crates.io, docs.rs and license badges
- keep test fixtures byte-exact on Windows

### Added

- Initial scaffold of the pure-Rust git engine.
  - `no_std + alloc` core: object ids (SHA-1/SHA-256), the blob/tree/commit/tag
    object model, loose + in-memory object databases, zlib compression over
    `compcol`, packfile reading with `OFS_DELTA`/`REF_DELTA` resolution and v2
    `.idx` lookup, references (loose + `packed-refs` + symrefs), the `DIRC`
    staging index, the git config parser, and the sans-IO smart protocol
    (pkt-line, capabilities, ref advertisement, fetch request).
  - `std` shell: the `Vfs` trait and its `StdFs` backend, `Repository`
    (`init`/`open`, object I/O, `HEAD`, config/index), and worktree checkout.
  - Feature-gated scaffolds for the HTTP (`rsurl`) and SSH (`puressh`)
    transports and the `upload-pack`/`receive-pack` server handlers.
  - A `puregit` CLI (git-compatible front end) with `init`, `hash-object`, `cat-file`, and `rev-parse`.
- Project `README.md` and a milestone-based `ROADMAP.md`.
- Combined loose + packed object database with cross-backend delta resolution;
  reachability/`RevWalk`; pack writing (`PackWriter` + `.idx`) and pack ingest
  (`explode_pack`); `write-tree` from the index.
- Local porcelain: `Repository::add_path` / `commit`, and CLI `add` /
  `write-tree` / `commit` / `log` / `unpack-objects`. Output is byte-compatible
  with canonical git (passes `git fsck`).
- Smart transfer protocol: `upload_pack` and `receive_pack` server handlers, a
  client `fetch` / `clone` / `push`, and an in-process `LocalTransport`.
- Smart-HTTP(S) transport over `rsurl` — clones real repositories from GitHub
  over HTTPS (pure-Rust TLS). CLI `git clone <url>`.
- SSH transport over `puressh` (single owned exec channel; strict
  `known_hosts`; password auth). CLI `clone` routes `ssh://` and scp-style URLs.
- Fixed an `inflate_capped` infinite loop (compcol's capped decoder spins at the
  exact-size cap with trailing pack bytes); reimplemented with a bounded
  scratch-buffer loop, plus `inflate_exact` for packfile iteration.
