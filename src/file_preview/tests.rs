use super::*;

// Exercise MIME dispatch with the same detector used at capture time.
fn detected_summary(bytes: &[u8]) -> Option<String> {
    summary(infer::get(bytes)?.mime_type(), bytes)
}

fn chunk(wave: &mut Vec<u8>, id: &[u8; 4], payload: &[u8]) {
    wave.extend_from_slice(id);
    wave.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    wave.extend_from_slice(payload);
    if payload.len() % 2 == 1 {
        wave.push(0);
    }
}

fn wave(encoding: u16, bits: u16, extra: &[u8], frames: usize) -> Vec<u8> {
    let channels = 2u16;
    let rate = 8000u32;
    let align = channels * bits.div_ceil(8);
    let mut fmt = Vec::new();
    fmt.extend(encoding.to_le_bytes());
    fmt.extend(channels.to_le_bytes());
    fmt.extend(rate.to_le_bytes());
    fmt.extend((rate * u32::from(align)).to_le_bytes());
    fmt.extend(align.to_le_bytes());
    fmt.extend(bits.to_le_bytes());
    fmt.extend(extra);
    let mut wave = b"RIFF\0\0\0\0WAVE".to_vec();
    chunk(&mut wave, b"JUNK", b"private");
    chunk(&mut wave, b"fmt ", &fmt);
    if encoding == 3 {
        chunk(&mut wave, b"fact", &(frames as u32).to_le_bytes());
    }
    chunk(&mut wave, b"data", &vec![0; frames * usize::from(align)]);
    let size = (wave.len() as u32 - 8).to_le_bytes();
    wave[4..8].copy_from_slice(&size);
    wave
}

#[test]
fn wav_counts_only_complete_frames_inside_the_data_chunk() {
    let mut pcm = wave(1, 24, &[], 80);
    pcm.extend(b"private trailing bytes");
    assert_eq!(
        detected_summary(&pcm).as_deref(),
        Some("WAV 2 ch 8000 Hz 0.01 s")
    );

    let mut float = wave(3, 32, &[0, 0], 80);
    // Both the RIFF and data sizes still claim 80 frames. Leave 8 and 7/8.
    float.truncate(float.len() - (72 * 8 - 7));
    assert_eq!(
        detected_summary(&float).as_deref(),
        Some("WAV 2 ch 8000 Hz 0.001 s")
    );

    float.truncate(float.len() - 8 * 8); // only the incomplete frame remains
    assert_eq!(
        detected_summary(&float).as_deref(),
        Some("WAV 2 ch 8000 Hz 0 s")
    );

    let mut ext = [0; 24];
    ext[0] = 22; // cbSize
    ext[2] = 20; // valid bits in a 24-bit PCM container
    ext[8..].copy_from_slice(&[
        1, 0, 0, 0, 0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71,
    ]);
    assert_eq!(
        detected_summary(&wave(0xfffe, 24, &ext, 1)).as_deref(),
        Some("WAV 2 ch 8000 Hz <1 ms")
    );
    ext[23] ^= 1;
    assert_eq!(detected_summary(&wave(0xfffe, 24, &ext, 1)), None);
}

#[test]
fn waveform_reflects_silence_and_an_off_center_peak_in_the_second_channel() {
    let mut source = wave(1, 16, &[], 256);
    let silent = waveform(&source).unwrap().into_rgb8();
    let end = source.len();
    let sample = end - 256 * 4 + 160 * 4 + 2;
    source[sample..sample + 2].copy_from_slice(&i16::MIN.to_le_bytes());
    let peak = waveform(&source).unwrap().into_rgb8();
    assert_eq!(peak.dimensions(), (256, 65));
    assert_ne!(silent.get_pixel(160, 0), silent.get_pixel(160, 32));
    assert_eq!(peak.get_pixel(160, 0), silent.get_pixel(160, 32));
    assert_eq!(peak.get_pixel(160, 64), silent.get_pixel(160, 32));
    assert_eq!(peak.get_pixel(159, 0), silent.get_pixel(159, 0));
    assert!(waveform(&wave(3, 32, &[0, 0], 256)).is_none());
}

#[test]
fn wav_requires_consistent_format_and_bounded_chunk_headers() {
    let base = wave(1, 16, &[], 10);
    let fmt = base.windows(4).position(|w| w == b"fmt ").unwrap() + 8;
    for (offset, replacement) in [(0, 6), (2, 0), (8, 1), (12, 1)] {
        let mut bad = base.clone();
        bad[fmt + offset..fmt + offset + 2].copy_from_slice(&u16::to_le_bytes(replacement));
        assert_eq!(detected_summary(&bad), None);
    }

    let mut bad = base.clone();
    bad[16..20].copy_from_slice(&u32::MAX.to_le_bytes());
    assert_eq!(detected_summary(&bad), None);
    let mut outside = base.clone();
    outside[4..8].copy_from_slice(&4u32.to_le_bytes());
    assert_eq!(detected_summary(&outside), None);
    let mut many = base;
    many.splice(12..12, b"JUNK\0\0\0\0".repeat(MAX_WAVE_CHUNKS));
    let size = many.len() as u32 - 8;
    many[4..8].copy_from_slice(&size.to_le_bytes());
    assert_eq!(detected_summary(&many), None);
}

fn streaminfo(samples: u64) -> Vec<u8> {
    // 20-bit samples, six channels, with both 24-bit frame sizes unknown.
    let mut flac = b"fLaC\x80\0\0\x22\x10\0\x10\0\0\0\0\0\0\0".to_vec();
    let fields = (48000u64 << 44) | (5 << 41) | (19 << 36) | samples;
    flac.extend(fields.to_be_bytes());
    flac.extend([0; 16]); // optional MD5
    flac
}

#[test]
fn flac_reads_the_first_complete_streaminfo_block() {
    let mut bytes = streaminfo(1u64 << 32);
    bytes[4] = 0; // followed by a final APPLICATION block
    bytes.extend(b"\x82\0\0\x0bTESTprivate");
    assert_eq!(
        detected_summary(&bytes).as_deref(),
        Some("FLAC 6 ch 48000 Hz 89478.485 s")
    );
    let unknown = streaminfo(0);
    assert_eq!(
        detected_summary(&unknown).as_deref(),
        Some("FLAC 6 ch 48000 Hz duration unknown")
    );
    assert_eq!(detected_summary(&unknown[..41]), None);
    for (offset, value) in [(4, 1), (7, 33), (8, 0), (10, 1)] {
        let mut bad = unknown.clone();
        bad[offset] = value;
        assert_eq!(detected_summary(&bad), None);
    }
    bytes[18..21].fill(0); // zero audio sample rate
    assert_eq!(detected_summary(&bytes), None);
}

// Stored zero-length files have CRC32 = 0 and need no compressed payload.
fn zip(names: &[&[u8]], comment: &[u8]) -> (Vec<u8>, usize, usize) {
    let mut bytes = Vec::new();
    let mut directory = Vec::new();
    for name in names {
        let offset = bytes.len() as u32;
        let mut local = [0; 30];
        local[..4].copy_from_slice(b"PK\x03\x04");
        local[4] = 20;
        local[26..28].copy_from_slice(&(name.len() as u16).to_le_bytes());
        bytes.extend(local);
        bytes.extend_from_slice(name);
        let mut central = [0; 46];
        central[..4].copy_from_slice(b"PK\x01\x02");
        central[4] = 20;
        central[6..32].copy_from_slice(&local[4..30]);
        central[42..46].copy_from_slice(&offset.to_le_bytes());
        directory.extend(central);
        directory.extend_from_slice(name);
    }
    let start = bytes.len();
    bytes.extend(&directory);
    let end = bytes.len();
    bytes.extend(b"PK\x05\x06\0\0\0\0");
    bytes.extend((names.len() as u16).to_le_bytes().repeat(2));
    bytes.extend((directory.len() as u32).to_le_bytes());
    bytes.extend((start as u32).to_le_bytes());
    bytes.extend((comment.len() as u16).to_le_bytes());
    bytes.extend(comment);
    (bytes, start, end)
}

#[test]
fn zip_counts_directory_records_and_skips_comments_and_names() {
    let (empty, _, _) = zip(&[], &[]);
    assert_eq!(detected_summary(&empty).as_deref(), Some("ZIP 0 entries"));
    let (single, _, _) = zip(&[b"private"], &[]);
    assert_eq!(detected_summary(&single).as_deref(), Some("ZIP 1 entry"));
    let mut comment = vec![0; u16::MAX.into()];
    comment[0..6].copy_from_slice(b"secret");
    // Even a footer-shaped suffix in the comment is not the directory end.
    let offset = comment.len() - empty.len();
    comment[offset..].copy_from_slice(&empty);
    let (multiple, _, _) = zip(&[b"one/", b"one/two"], &comment);
    assert_eq!(
        detected_summary(&multiple).as_deref(),
        Some("ZIP 2 entries")
    );
}

#[test]
fn zip_rejects_inconsistent_split_or_zip64_records() {
    let (archive, central, end) = zip(&[b"private"], b"comment");
    for (index, patch) in [
        (end + 6, &[1][..]),         // multi-disk
        (end + 8, &[2, 0, 2, 0]),    // inflated count in both count fields
        (end + 8, &[255; 4]),        // ZIP64 counts
        (end + 12, &[0]),            // directory size mismatch
        (central, b"X"),             // directory signature
        (central + 28, &[255, 255]), // variable fields cross end record
        (central + 34, &[1]),        // entry on another disk
        (central + 42, &[1]),        // no local header here
        (central + 20, &[255; 4]),   // ZIP64 entry size
        (18, &[255; 4]),             // ZIP64 local entry
    ] {
        let mut bad = archive.clone();
        bad[index..index + patch.len()].copy_from_slice(patch);
        assert_eq!(detected_summary(&bad), None);
    }
    assert_eq!(detected_summary(&archive[..archive.len() - 1]), None);
    let names = vec![b"a".as_slice(); usize::from(MAX_ZIP_ENTRIES) + 1];
    assert_eq!(detected_summary(&zip(&names, &[]).0), None);
    // Reinterpret part of the name as a well-formed ZIP64 extra field.
    let mut zip64 = archive;
    zip64[central + 28] = 3;
    zip64[central + 30] = 4;
    zip64[central + 49..central + 53].copy_from_slice(&[1, 0, 0, 0]);
    assert_eq!(detected_summary(&zip64), None);
}

#[test]
fn pdf_requires_a_complete_supported_header_line() {
    for version in [b"1.0", b"1.7", b"2.0"] {
        let mut bytes = b"%PDF-".to_vec();
        bytes.extend(version);
        bytes.extend(b"\r\n1 0 obj\n<< /Title (private) /Count 373 >>\nendobj");
        assert_eq!(
            detected_summary(&bytes),
            Some(format!("PDF {}", std::str::from_utf8(version).unwrap()))
        );
    }
    for bytes in [
        b"%PDF-1.".as_slice(),
        b"%PDF-1.7",
        b"%PDF-1.70\n",
        b"%PDF-1.8\n",
        b"%PDF-2.x\n",
    ] {
        assert_eq!(detected_summary(bytes), None);
    }
}
