//! Bounded metadata summaries for recognized file types. All output is built
//! from fixed labels and numeric fields, never from file names, tags or text.

pub(crate) fn summary(mime: &str, bytes: &[u8]) -> Option<String> {
    match mime {
        "audio/x-wav" | "audio/wav" => {
            let (format, data) = wave_data(bytes)?;
            let frames = data.len() / usize::from(format.frame_bytes);
            Some(audio_label(
                "WAV",
                format.rate,
                format.channels,
                Some(frames as u64),
            ))
        }
        "audio/x-flac" | "audio/flac" => flac(bytes),
        "application/zip" => {
            let count = zip_entries(bytes)?;
            let noun = if count == 1 { "entry" } else { "entries" };
            Some(format!("ZIP {count} {noun}"))
        }
        "application/pdf" => {
            let [major, b'.', minor, b'\r' | b'\n', ..] = bytes.strip_prefix(b"%PDF-")? else {
                return None;
            };
            matches!((major, minor), (b'1', b'0'..=b'7') | (b'2', b'0'))
                .then(|| format!("PDF {}.{}", char::from(*major), char::from(*minor)))
        }
        _ => None,
    }
}

fn u16_le(bytes: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        bytes.get(offset..)?.first_chunk().copied()?,
    ))
}

fn u32_le(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        bytes.get(offset..)?.first_chunk().copied()?,
    ))
}

fn audio_label(format: &str, rate: u32, channels: u16, frames: Option<u64>) -> String {
    let duration = match frames {
        Some(frames) => {
            // WAV sizes are 32-bit and FLAC sample counts are 36-bit.
            let millis = frames * 1000 / u64::from(rate);
            match (frames, millis) {
                (1.., 0) => "<1 ms".to_owned(),
                (_, ms) if ms % 1000 == 0 => format!("{} s", ms / 1000),
                (_, ms) => {
                    let seconds = format!("{}.{:03}", ms / 1000, ms % 1000);
                    format!("{} s", seconds.trim_end_matches('0'))
                }
            }
        }
        None => "duration unknown".to_owned(),
    };
    format!("{format} {channels} ch {rate} Hz {duration}")
}

struct WaveFormat {
    pcm16: bool,
    rate: u32,
    channels: u16,
    frame_bytes: u16,
}

fn wave_format(fmt: &[u8]) -> Option<WaveFormat> {
    let mut encoding = u16_le(fmt, 0)?;
    let channels = u16_le(fmt, 2)?;
    let rate = u32_le(fmt, 4)?;
    let frame_bytes = u16_le(fmt, 12)?;
    let bits = u16_le(fmt, 14)?;
    if fmt.len() != 16 && fmt.len() != 18 + usize::from(u16_le(fmt, 16)?) {
        return None;
    }
    if encoding == 0xfffe {
        // WAVEFORMATEXTENSIBLE stores the encoding in the subtype GUID.
        let valid_bits = u16_le(fmt, 18)?;
        if valid_bits == 0
            || valid_bits > bits
            || fmt.get(26..40)? != [0, 0, 0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71]
        {
            return None;
        }
        encoding = u16_le(fmt, 24)?;
    }
    match encoding {
        1 if bits > 0 => {}
        3 if matches!(bits, 32 | 64) => {}
        _ => return None,
    }
    if channels == 0
        || rate == 0
        || channels.checked_mul(bits.div_ceil(8))? != frame_bytes
        || rate.checked_mul(u32::from(frame_bytes))? != u32_le(fmt, 8)?
    {
        return None;
    }
    Some(WaveFormat {
        pcm16: encoding == 1 && bits == 16,
        rate,
        channels,
        frame_bytes,
    })
}

const MAX_WAVE_CHUNKS: usize = 256;

fn wave_data(bytes: &[u8]) -> Option<(WaveFormat, &[u8])> {
    let riff = bytes.strip_prefix(b"RIFF")?;
    let declared = u32_le(riff, 0)? as usize;
    let body = riff.get(4..)?;
    let mut chunks = body
        .get(..declared.min(body.len()))?
        .strip_prefix(b"WAVE")?;
    let mut format: Option<WaveFormat> = None;
    for _ in 0..MAX_WAVE_CHUNKS {
        let id = chunks.get(..4)?;
        let size = u32_le(chunks, 4)? as usize;
        let payload = chunks.get(8..)?;
        if id == b"data" {
            let data = &payload[..size.min(payload.len())];
            return Some((format?, data));
        }
        if id == b"fmt " {
            if format.is_some() {
                return None;
            }
            format = Some(wave_format(payload.get(..size)?)?);
        }
        chunks = payload.get(size.checked_add(size % 2)?..)?;
    }
    None
}

/// Plot sampled absolute peaks from the original PCM frames. Each column covers
/// a time interval and samples at most 64 frames, including both endpoints.
pub(crate) fn waveform(bytes: &[u8]) -> Option<image::DynamicImage> {
    const WIDTH: u32 = 256;
    const HEIGHT: u32 = 65;
    const MID: u32 = HEIGHT / 2;
    let (fmt, data) = wave_data(bytes)?;
    if !fmt.pcm16 || fmt.channels > 32 {
        return None;
    }
    let frame_bytes = usize::from(fmt.frame_bytes);
    let frames = data.len() / frame_bytes;
    if frames == 0 {
        return None;
    }

    let mut image = image::RgbImage::from_pixel(WIDTH, HEIGHT, image::Rgb([30, 35, 42]));
    let ink = image::Rgb([100, 206, 191]);
    let boundary = |x| (u64::from(x) * frames as u64 / u64::from(WIDTH)) as usize;
    for x in 0..WIDTH {
        let start = boundary(x);
        let count = (boundary(x + 1) - start).max(1);
        let samples = count.min(64);
        let mut peak = 0u16;
        for i in 0..samples {
            let offset = (i as u64 * (count - 1) as u64 / (samples - 1).max(1) as u64) as usize;
            let frame_start = (start + offset) * frame_bytes;
            for channel in data[frame_start..frame_start + frame_bytes].chunks_exact(2) {
                peak = peak.max(i16::from_le_bytes([channel[0], channel[1]]).unsigned_abs());
            }
        }
        let radius = (u32::from(peak) * MID + 16384) / 32768;
        for y in MID - radius..=MID + radius {
            image.put_pixel(x, y, ink);
        }
    }
    Some(image.into())
}

fn flac(bytes: &[u8]) -> Option<String> {
    let header = bytes.strip_prefix(b"fLaC")?.get(..38)?;
    if header[0] & 0x7f != 0 || header[1..4] != [0, 0, 34] {
        return None;
    }
    let min_block = u16::from_be_bytes(header[4..6].try_into().ok()?);
    let max_block = u16::from_be_bytes(header[6..8].try_into().ok()?);
    if min_block < 16
        || min_block > max_block
        || (header[11..14] != [0; 3] && header[8..11] > header[11..14])
    {
        return None;
    }
    let packed = u64::from_be_bytes(header[14..22].try_into().ok()?);
    let rate = (packed >> 44) as u32;
    let channels = ((packed >> 41) & 7) as u16 + 1;
    let bits = ((packed >> 36) & 31) + 1;
    let samples = packed & ((1 << 36) - 1);
    if rate == 0 || bits < 4 {
        return None;
    }
    Some(audio_label(
        "FLAC",
        rate,
        channels,
        (samples != 0).then_some(samples),
    ))
}

const MAX_ZIP_ENTRIES: u16 = 4096;

// Extra fields are length-prefixed. ZIP64 can be used by a single entry even
// when the archive has a classic end record (e.g. a streaming writer).
fn ordinary_extras(mut extra: &[u8]) -> Option<()> {
    for _ in 0..64 {
        if extra.is_empty() {
            break;
        }
        if u16_le(extra, 0)? == 1 {
            return None;
        }
        extra = extra.get(4 + usize::from(u16_le(extra, 2)?)..)?;
    }
    extra.is_empty().then_some(())
}

fn zip_entries(bytes: &[u8]) -> Option<u16> {
    const FOOTER: usize = 22;
    let last = bytes.len().checked_sub(FOOTER)?;
    // The end record is followed only by its (at most 65535-byte) comment.
    // Match the exact end position before walking any directory records.
    let (end, offset, count) = (last.saturating_sub(u16::MAX.into())..=last)
        .rev()
        .find_map(|pos| {
            let footer = &bytes[pos..];
            if !footer.starts_with(b"PK\x05\x06") || usize::from(u16_le(footer, 20)?) != last - pos
            {
                return None;
            }
            let count = u16_le(footer, 10)?;
            let offset = u32_le(footer, 16)?;
            let size = u32_le(footer, 12)?;
            if footer[4..8] != [0; 4]
                || u16_le(footer, 8)? != count
                || count > MAX_ZIP_ENTRIES
                || offset == u32::MAX
                || size == u32::MAX
                || pos.checked_sub(size as usize)? != offset as usize
                || (count == 0 && pos != 0)
            {
                return None;
            }
            Some((pos, offset as usize, count))
        })?;
    let locals = bytes.get(..offset)?;
    let mut directory = bytes.get(offset..end)?;
    for _ in 0..count {
        if !directory.starts_with(b"PK\x01\x02") || u16_le(directory, 34)? != 0 {
            return None;
        }
        let compressed = u32_le(directory, 20)?;
        let local_offset = u32_le(directory, 42)?;
        if compressed == u32::MAX || u32_le(directory, 24)? == u32::MAX || local_offset == u32::MAX
        {
            return None;
        }
        let name = usize::from(u16_le(directory, 28)?);
        let extra = usize::from(u16_le(directory, 30)?);
        let comment = usize::from(u16_le(directory, 32)?);
        ordinary_extras(directory.get(46 + name..46 + name + extra)?)?;
        directory = directory.get(46 + name + extra + comment..)?;

        let local = locals.get(local_offset as usize..)?;
        if !local.starts_with(b"PK\x03\x04")
            || u32_le(local, 18)? == u32::MAX
            || u32_le(local, 22)? == u32::MAX
        {
            return None;
        }
        let name_end = 30 + usize::from(u16_le(local, 26)?);
        let data_start = name_end + usize::from(u16_le(local, 28)?);
        ordinary_extras(local.get(name_end..data_start)?)?;
        local.get(data_start..)?.get(..compressed as usize)?;
    }
    directory.is_empty().then_some(count)
}

#[cfg(test)]
mod tests;
