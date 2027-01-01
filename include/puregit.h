#ifndef PUREGIT_H
#define PUREGIT_H
#include <stddef.h>
#include <stdint.h>
#ifdef __cplusplus
extern "C" {
#endif

/* puregit ABI. Do not mix these declarations or handles with libgit2.
 * Handles are caller-owned. Serialize access to each handle. All strings
 * are NUL-terminated UTF-8 except paths inside the repository (raw bytes),
 * commit messages (bytes) and blobs. Object IDs are hex strings.
 * ID writers take a separate writable buffer of at least 41 (SHA-1) or
 * 65 (SHA-256) bytes. No output buffer may overlap an input.
 */
typedef struct git_repository git_repository;
typedef struct git_object git_object;
enum { GIT_OK = 0, GIT_ERROR = -1, GIT_ENOTFOUND = -3, GIT_EINVALID = -6 };
enum { GIT_OBJECT_COMMIT = 1, GIT_OBJECT_TREE, GIT_OBJECT_BLOB, GIT_OBJECT_TAG };
#define GIT_OID_HEXSZ 64

/* Errors are thread-local and borrowed until the next call. */
const char *git_error_last(void);
const char *git_libgit2_version_string(void);
int git_repository_open(git_repository **out, const char *path);
int git_repository_init(git_repository **out, const char *path, unsigned is_bare);
void git_repository_free(git_repository *);
int git_repository_head_id(char *, size_t, git_repository *);
int git_reference_name_to_id(char *, size_t, git_repository *, const char *name);
int git_object_lookup(git_object **out, git_repository *, const char *oid);
int git_object_type(const git_object *);
int git_object_id(char *, size_t, const git_object *);
void git_object_free(git_object *);
/* Content and message pointers are borrowed until git_object_free. */
const uint8_t *git_blob_rawcontent(const git_object *);
size_t git_blob_rawsize(const git_object *);
const char *git_commit_message(const git_object *);
int git_commit_tree_id(char *, size_t, const git_object *);
size_t git_commit_parentcount(const git_object *);
int git_commit_parent_id(char *, size_t, const git_object *, size_t index);

/* Return zero to continue or any nonzero code to stop and return it.
 * Callback arguments are borrowed for that invocation only. Do not free,
 * modify or re-enter the repository, throw or longjmp from a callback.
 * Path bytes have an explicit length and no trailing NUL.
 */
typedef int (*git_entry_cb)(const uint8_t *path, size_t len, uint32_t mode,
                            const char *oid, uint8_t stage, void *payload);
typedef int (*git_change_cb)(const uint8_t *path, size_t len,
                             uint8_t x, uint8_t y, void *payload);
typedef int (*git_remote_cb)(const char *name, const char *url, void *payload);
int git_tree_foreach(const git_repository *, const char *tree, git_entry_cb, void *);
int git_index_foreach(const git_repository *, git_entry_cb, void *);
/* Either tree may be NULL to represent the empty tree. X is A/M/D, Y is space. */
int git_diff_tree_to_tree(const git_repository *, const char *old_tree,
                          const char *new_tree, git_change_cb, void *);
/* Porcelain XY codes, no renames, all untracked files. */
int git_status_foreach(const git_repository *, git_change_cb, void *);
int git_remote_foreach(const git_repository *, git_remote_cb, void *);

int git_blob_create_from_buffer(char *, size_t, git_repository *, const uint8_t *, size_t);
int git_index_add_bypath(char *, size_t, git_repository *, const char *path);
int git_index_write_tree(char *, size_t, git_repository *);
/* Uses configured author and committer identities. Advances HEAD. */
int git_commit_index(char *, size_t, git_repository *, const char *message);

/* Requires the Rust client feature (on by default). Pass distinct handles.
 * Fetch updates branches under refs/remotes/<name>/ only. Push requires fully qualified
 * branch names and a bare destination and only permits fast-forwards.
 */
int git_remote_fetch_local(git_repository *, const git_repository *remote, const char *name);
int git_remote_push_local(const git_repository *, git_repository *remote,
                          const char *source, const char *destination);

#ifdef __cplusplus
}
#endif
#endif
