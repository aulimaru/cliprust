# Sensitive clipboard entries

By default, `cliprust store` skips an event marked `CLIPBOARD_STATE=sensitive` before
reading stdin or opening the configuration or database. This includes
`x-kde-passwordManagerHint` when the clipboard producer and watcher forward
that hint. A skipped event has no history entry or length measurement.

To record lengths for marked events, opt in on the watcher's `store` command.

```sh
wl-paste --watch cliprust store --count-marked
```

With this flag, an active watcher counts marked input in a fixed-size memory
buffer. A paused watcher skips the input. After counting, the watcher checks
the recording state again under the database lock before storing a summary.
Only the completed summary enters history, regardless of `sensitive_storage` or file
type. Valid UTF-8 produces `[sensitive content] (X bytes, Y characters)`.
Characters are Unicode scalar values, including NUL, whitespace and combining
marks. Invalid UTF-8, including an incomplete final character, produces
`[sensitive content] (X bytes)`. Empty input is skipped. A read or count
failure discards the partial counts. Both summary forms remain visible at any
preview width, survive `purge-sensitive`, and decode as the summary itself,
including after a rebuild. Unmarked events follow the configured storage
policy with or without the flag.

## Choose what to store for unmarked events

| `sensitive_storage` | Numeric file and `decode` | List and picker preview |
| --- | --- | --- |
| `"redact"` (default) | Exact clipboard bytes | `[sensitive content]` for a detected credential |
| `"length-only"` | A length summary for detected sensitive text | The same summary in full, even at preview width zero |

To enable replacement for subsequent captures, set this in the watcher's
cliprust configuration file.

```toml
sensitive_storage = "length-only"
```

For example, copying the synthetic text `password=猫` followed by one newline
produces `[sensitive content] (13 bytes, 11 characters)`. The counts cover
the entire untrimmed clipboard payload, including the label and newline.
Characters are Unicode scalar values. A combining mark counts separately.

Length-only capture checks the full text before deduplication, creating a
temporary or numeric content file, or generating a thumbnail. Only the summary
enters the storage path. Entries with equal counts can therefore deduplicate.
Selecting, decoding, or rebuilding such an entry returns or displays the
summary. An exact literal copy of a canonical summary looks the same.
Unmatched input follows the ordinary storage path.

For a retained redacted entry, the numeric file's size in bytes is the exact
original length. The preview cache has no scalar count for that entry. For a
length-only entry, read the original counts from the cached summary. The
numeric file's size then measures the summary itself.

Changing the setting affects future stores. Earlier captures, backups and
copies in other programs can still contain the original. Numeric files and
metadata are unencrypted. New history files have Unix mode `0600` and new
database directories have mode `0700`. Processes running as the same user
can read them.

## What detection covers

- Credential assignments and command-line flags, private-key headers, Basic
  and Bearer authentication, and recognizable provider token prefixes. Examples
  include GitHub, GitLab, AWS, Google, Slack, Stripe, npm, PyPI and Hugging Face.
- URL user information, known Slack and Discord webhook paths, and common
  credential query or fragment names such as `access_token`, `api_key`,
  `sig` and `X-Amz-Signature`. Names are matched literally, ignoring ASCII
  case. Ambiguous names such as `code` and `key` need a recognizable OAuth
  path or a token-like value. Percent-encoded names and unfamiliar URL formats
  can escape detection.
- Password-like ASCII strings and opaque hex or base64-like values. Hashes,
  identifiers, documentation examples, and ordinary query values with
  credential-like names can match. A match establishes neither validity nor
  ownership of a credential.

Credential detection for length-only capture and purge inspects complete UTF-8
text. Recognized binary formats, invalid UTF-8 and NUL-containing payloads are
excluded. Text formats such as shell scripts, HTML and PEM are eligible.
Binary signatures can coincide
with the beginning of ordinary text. The detector does not unpack archives,
extract text from images or documents, decode arbitrary encodings, or discover
every password. Weak passwords, natural-language passphrases, unfamiliar token
formats, and secrets without recognizable context can be missed.

In the default mode, plain-text previews check up to the first 2,000 bytes and
cache at most 500 source characters. A late credential can therefore have an
ordinary preview. Listing, `last` and `second-last` suppress thumbnails for
redacted entries. `debug` omits clipboard previews.

Preview policy upgrades recheck the cached display text under the database
lock. Previously hidden placeholders and partial credential prefixes in old
caches stay protected. Upgrading the cache leaves numeric files intact and
cannot discover credentials beyond an old preview. `decode`, `expire` and
`purge-sensitive` skip this cache upgrade. The panel classifies stale previews
for display without rewriting the index. When returning to an older binary,
use its `--rebuild-db` option to regenerate compatible metadata.

## Purge previously captured originals

```sh
cliprust purge-sensitive --dry-run
cliprust purge-sensitive
```

Both commands report a count followed by matching numeric IDs, one per line.
Dry-run leaves the index, content and thumbnails intact. Each invocation scans
the current index under the database lock, so new captures can change the set
between commands. The scan checks original text even when its cached preview
is ordinary. A cached placeholder alone cannot trigger deletion. Canonical
length summaries are preserved.

Purge requires a readable, valid index and indexed content files. It does not
rebuild missing or corrupt metadata. It plans all matches before committing
the updated index atomically, then unlinks matching originals and their
numbered thumbnails, including legacy extensions. `sync_writes` applies to
these changes.

Purge covers indexed entries only. An interrupted write or failed unlink can
leave an orphan on disk, and a later rebuild can reimport it. To retry cleanup
for a known ID, pass that ID to `cliprust delete`. To remove all history and
orphaned numeric files and numbered thumbnails, use `cliprust clear` on a
directory dedicated to cliprust. Unlinking files provides no secure erase
guarantee for storage media, snapshots or backups.
