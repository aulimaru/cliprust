# cliprust

cliprust is a Wayland clipboard history manager written in Rust, inspired by
[cliphist](https://github.com/sentriz/cliphist). It stores each clipboard entry as
a file and works in shell pipelines with `wl-paste`, `wl-copy`, and pickers such
as Wofi or Rofi.

## Features

- Store text, images, and other clipboard data without changing the original bytes.
- Select, decode, delete, and recover history entries.
- Show image thumbnails in Wofi and Rofi.
- Keep large clipboard entries without duplicating matching recent content.
- Skip clipboard events marked sensitive and redact recognizable credentials
  from history previews.

## Install

Install with the [Rust toolchain](https://rustup.rs):

```sh
cargo install --git https://github.com/aulimaru/cliprust
```

To install a local checkout:

```sh
cargo install --path .
```

The examples below also require `wl-clipboard` and the chosen picker.

## Get started

Start one watcher per Wayland session:

```sh
wl-paste --watch cliprust store
```

For example, add this to a Hyprland configuration:

```text
exec-once = wl-paste --watch cliprust store
```

Use these commands to pause recording without stopping the watcher, check its
state, and resume recording.

```sh
cliprust pause
cliprust status
cliprust resume
```

The setting persists per database. `status` prints `paused` or `active`.
A new database starts active. You can repeat `pause` or `resume` safely.
Existing entries remain readable while paused. Clearing or rebuilding history
preserves the recording state.

Select a previous entry with Wofi and copy its original content:

```sh
cliprust list | wofi -d | cliprust decode | wl-copy
```

To combine several text entries in selection order, mark them with Tab in fzf:

```sh
cliprust list | fzf --multi --no-sort | cliprust decode --multiple
```

By default, `--multiple` writes one newline between entries. Use
`--separator ' | '` to change it or `--separator ''` to concatenate the original
bytes directly. An empty selection, an invalid row, or an entry that cannot be
opened makes decode fail before it writes any output.

To show image thumbnails with Wofi or Rofi:

```sh
cliprust -g wofi list | wofi -d -I | cliprust decode | wl-copy
cliprust -g rofi list | rofi -dmenu -show-icons | cliprust decode | wl-copy
```

To keep the current clipboard when the picker is cancelled, guard the selection:

```sh
cliprust list | wofi -d | {
    IFS= read -r selection &&
        test -n "$selection" &&
        printf '%s\n' "$selection" | cliprust decode | wl-copy
}
```

Wofi can use `-k /dev/null` to prevent its cache from reordering entries.

Delete a selected entry or clear history:

```sh
cliprust list | wofi -d | cliprust delete
cliprust clear
```

Use a directory dedicated to cliprust: `clear` also removes orphaned numeric
content files and numbered thumbnails left by interrupted operations.

To expire entries older than 30 days, run `cliprust expire --older-than 30d`.
Use a positive whole number followed by `s`, `m`, `h`, `d`, or `w` for seconds,
minutes, hours, days, or weeks. Age is measured from the content file's
modification time. Promoting an older duplicate updates that time. Storing a
duplicate that is already newest does not update it.

Only indexed entries strictly older than the cutoff and their referenced
thumbnails are removed. Entries at the cutoff or in the future are kept, as
are unindexed files. If the index is missing or corrupt, or an indexed content
file is missing, `expire` reports an error before removing anything. It skips
automatic recovery and rejects `--rebuild-db`.

`expire` saves the updated index before deleting files. If file removal fails,
fix the reported filesystem error and pass the affected entry number to
`cliprust delete` to retry cleanup.

`cliprust last` and `cliprust second-last` show the most recent entries. To copy a
known entry directly:

```sh
printf '42\n' | cliprust decode | wl-copy
```

Run `cliprust --help` for all commands and options.

## Configuration

The default configuration is created at `$XDG_CONFIG_HOME/cliprust/config.toml`,
falling back to `$HOME/.config/cliprust/config.toml`. Use `--config <FILE>` to select
another file. The default database follows `XDG_DATA_HOME`, usually
`~/.local/share/cliprust` on Linux.

```toml
db_dir_path = "~/.local/share/cliprust"
max_dedupe_depth = 100
max_items = 750
preview_width = 100
generate_thumb = "None"
sync_writes = false
rebuild_db_on_corrupt = false
rebuild_on_access_failure = false
```

- `db_dir_path`: Directory for clipboard history. Paths starting with `~/` expand
  relative to the home directory.
- `max_dedupe_depth`: Number of recent entries checked for identical content;
  `0` disables deduplication. A match is moved to the newest position.
- `max_items`: Maximum retained entries; must be greater than zero. Reducing the
  limit takes effect on the next store or rebuild.
- `preview_width`: Maximum displayed preview characters. Sensitive placeholders
  remain fully visible.
- `generate_thumb`: `"None"`, `"Wofi"`, or `"Rofi"`. Recognized images receive PNG
  thumbnails of up to 256 by 256 pixels; failures retain a regular preview and
  the original content.
- `sync_writes`: Synchronize affected history files and directories before
  returning. Defaults to `false`; see persistence below.
- `rebuild_db_on_corrupt`: Rebuild corrupt metadata automatically. Defaults to
  `false`; other filesystem errors remain errors.
- `rebuild_on_access_failure`: Rebuild metadata when store or decode detects a
  missing content file. Defaults to `false`; a failed decode still reports failure.

Command-line options override the corresponding configuration value for the
current invocation. For example:

```sh
cliprust --max-items 1000 --max-preview-width 80 list
cliprust --generate-thumb wofi list
cliprust --db-path ~/clipboard-history list
```

Boolean switches enable their setting; omitting one preserves the configured
value. Invalid configuration is reported rather than silently selecting another
history directory.

## Privacy

If `store` finds recording paused, it exits successfully before reading stdin.
A store that already started reading can continue reading. Before saving, it
checks again under the same database lock used by `pause` and `resume`. A store
already holding the lock can commit before the pause takes effect. A store
that reaches the locked check during the pause skips the entry. If recording
has already resumed by then, it can save the entry.

Clipboard events marked `CLIPBOARD_STATE=sensitive` are skipped before reading
stdin or creating history files. With a `wl-paste` version that forwards
`x-kde-passwordManagerHint` as this state, the normal watcher excludes marked
password-manager content. Producers that do not forward the signal cannot be
identified from raw stdin alone.

Recognizable keys, tokens, credential assignments, private keys, and password-like
or encoded opaque content are displayed as `[sensitive content]`. The entry
remains selectable, and `decode` retrieves the original bytes. This protection
also applies to `last`, `second-last`, and picker thumbnails. `debug` prints
configuration, indices, and counts without clipboard previews.

Detection is heuristic: some identifiers or hashes may be hidden, while weak
passwords, natural-language passphrases, unfamiliar formats, and secrets in
images may be missed. Stored history is not encrypted. Accepted content remains
readable in its history file and through `decode`. New files use Unix permissions
`0600` and new database directories use `0700`; these do not isolate processes
running as the same user.

Listing history automatically upgrades old preview metadata and preserves the
original content files. To return to an older cliprust binary, use its
`--rebuild-db` option to reconstruct compatible metadata.

## Persistence and recovery

Metadata uses atomic replacement. Filesystem synchronization is disabled by
default, so power loss or an operating-system crash can lose or reorder recent
writes. Set `sync_writes = true` or enable it for a watcher:

```sh
wl-paste --watch cliprust --sync-writes store
```

Synchronization adds latency and covers files affected by the current mutation.
A later invocation with `--sync-writes` does not flush all earlier asynchronous
stores. Read-only commands do not synchronize history except when committing a
required preview metadata upgrade.

Listing history or storing an entry automatically rebuilds missing metadata
from numeric content files. To rebuild damaged metadata explicitly:

```sh
cliprust --rebuild-db list
```

Recovery leaves content files unchanged, orders entries by their modification
times, and applies the configured capacity. Temporary files, extensions,
directories, and symlinks are ignored. Permission errors are reported without
rebuilding.
