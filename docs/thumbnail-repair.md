# Repair missing picker thumbnails

Run `cliprust repair-thumbnails` when an indexed image has lost its picker
thumbnail. No picker or stdin selection is required. The command works with
any `generate_thumb` setting.

Repair reads the existing history index under the database lock. For each
non-redacted entry with a recorded thumbnail filename and a missing thumbnail,
it reads the numbered original and writes a PNG of up to 256 by 256 pixels.
The file is published atomically at the recorded path in `thumbs/`, including
when older metadata records a different extension. Existing regular thumbnails
are left in place without checking their contents. A symlink or other unexpected
file type at the thumbnail path or in place of the `thumbs` directory is an error.

Repair leaves the index, entry order, and original files unchanged. It skips
redacted previews, entries without recorded thumbnails, and unindexed files.
It does not upgrade legacy metadata, apply `max_items`, or remove orphaned
files. A missing or invalid index is an error even when automatic recovery is
enabled. Combining repair with `--rebuild-db` is also an error.

Success is silent, including when there is nothing to repair. If an original
is missing or unreadable, image decoding fails, or a thumbnail cannot be
written, repair continues with the remaining entries. It reports failed entry
indices on stderr and exits with a nonzero status. Successful repairs stay in
place when the command is retried.
