# File previews

When cliprust recognizes one of these formats, it caches a compact text label
alongside the history entry. The size at the end of each label comes from the
entire stored file. The picker uses this cached preview, and `preview_width` controls
how much of the label fits in a list row.

| Format | Example label | Metadata used |
| --- | --- | --- |
| WAV | `WAV 2 ch 48000 Hz 1.5 s 281.3 KiB` | Channel count and sample rate from the format chunk. Duration counts complete frames available in the data chunk. |
| FLAC | `FLAC 6 ch 48000 Hz duration unknown 3.2 MiB` | Channel count, rate, and total sample count from the first STREAMINFO block. A zero sample count means the duration is unknown. |
| ZIP | `ZIP 3 entries 1.4 KiB` | Number of central directory entries, including explicit directory entries. |
| PDF | `PDF 1.7 42.0 KiB` | Version on the first header line (1.0 through 1.7, or 2.0). |

WAV supports little-endian RIFF with PCM or IEEE float samples, including their
extensible format headers. It examines up to 256 chunks and skips other chunks
by length. If audio data ends early, duration uses only the available complete
frames. FLAC reads the fixed-size STREAMINFO block. Both labels display duration
to millisecond precision.

16-bit PCM WAV audio with one to 32 channels also gets a 256 × 65 PNG waveform
for the thumbnail picker modes. Each column samples up to 64 frames from its
time interval and displays the strongest amplitude across all channels. Short
peaks between sampled frames in long recordings may be missed. Other supported
audio formats use their metadata label.

ZIP checks the end record, central directory boundaries, entry headers and
local header references for ordinary single-disk archives. It searches the
format's maximum 65,535-byte comment range and checks up to 4,096 entries and
64 extra fields per header. ZIP64 and split archives use the generic label.

For a recognized file with unsupported or insufficient metadata, the preview
shows its MIME type and size. These summaries use numeric metadata only.
Archive contents, filenames, audio tags, PDF text and page counts are never
extracted. Selecting a row for `decode` returns the original bytes, including
when the label is truncated.

## Existing history

New entries receive these labels when stored. Existing entries retain their
cached previews, including when deduplication promotes an entry. To refresh
those previews explicitly, run `cliprust --rebuild-db list`. Rebuilding is
optional. It orders entries by modification time and applies the configured
`max_items` limit, which can remove older entries.
