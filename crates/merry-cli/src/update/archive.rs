//! Safe, size-bounded extraction of the single Merry binary from `.tar.gz` and
//! `.zip` release archives.

use super::enabled::UpdateError;
use flate2::read::GzDecoder;
use std::{
    fs::File,
    io::{self, BufReader, Read, Write},
    path::Path,
};

/// Maximum decompressed binary size allowed from a release archive (128 MiB).
pub(super) const MAX_BINARY_BYTES: u64 = 128 * 1024 * 1024;
const TAR_BLOCK_SIZE: usize = 512;
const MAX_METADATA_ENTRY_BYTES: usize = 64 * 1024;

/// Extracts the exact regular-file entry `expected_entry` from a `.tar.gz`
/// archive into `dest_path`, rejecting path traversal, symlinks, and oversized
/// payloads.
pub(super) fn extract_binary_from_tar_gz(
    archive_path: &Path,
    expected_entry: &str,
    dest_path: &Path,
    max_bytes: u64,
) -> Result<u64, UpdateError> {
    let file = File::open(archive_path).map_err(|source| {
        UpdateError::Archive(format!(
            "failed to open archive {}: {source}",
            archive_path.display()
        ))
    })?;
    let mut decoder = GzDecoder::new(BufReader::new(file));
    extract_binary_from_tar_reader(&mut decoder, expected_entry, dest_path, max_bytes)
}

/// Extracts the exact regular-file entry `expected_entry` from a `.zip`
/// archive into `dest_path`, rejecting path traversal, symlinks, and oversized
/// payloads.
pub(super) fn extract_binary_from_zip(
    archive_path: &Path,
    expected_entry: &str,
    dest_path: &Path,
    max_bytes: u64,
) -> Result<u64, UpdateError> {
    let file = File::open(archive_path).map_err(|source| {
        UpdateError::Archive(format!(
            "failed to open zip archive {}: {source}",
            archive_path.display()
        ))
    })?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|source| UpdateError::Archive(format!("invalid zip archive: {source}")))?;

    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).map_err(|source| {
            UpdateError::Archive(format!("failed to read zip entry {index}: {source}"))
        })?;
        let entry_name = entry.name().map_err(|source| {
            UpdateError::Archive(format!("invalid zip entry name at index {index}: {source}"))
        })?;
        let normalized = normalize_archive_entry_path(entry_name.as_ref())?;
        if normalized != expected_entry {
            continue;
        }
        if !entry.is_file() || entry.is_symlink() {
            return Err(UpdateError::Archive(format!(
                "archive entry `{expected_entry}` is not a regular file"
            )));
        }
        if entry.size() > max_bytes {
            return Err(UpdateError::Archive(format!(
                "archive entry `{expected_entry}` exceeds maximum size ({} > {max_bytes} bytes)",
                entry.size()
            )));
        }
        return copy_bounded(&mut entry, dest_path, max_bytes);
    }

    Err(UpdateError::Archive(format!(
        "archive did not contain expected binary `{expected_entry}`"
    )))
}

fn extract_binary_from_tar_reader<R: Read>(
    reader: &mut R,
    expected_entry: &str,
    dest_path: &Path,
    max_bytes: u64,
) -> Result<u64, UpdateError> {
    let mut header = [0_u8; TAR_BLOCK_SIZE];
    let mut pax_path: Option<String> = None;
    let mut pax_size: Option<u64> = None;
    let mut gnu_long_name: Option<String> = None;
    let mut zero_blocks = 0_u8;

    loop {
        if !read_tar_header_block(reader, &mut header)? {
            break;
        }
        if header.iter().all(|&b| b == 0) {
            zero_blocks += 1;
            if zero_blocks >= 2 {
                break;
            }
            continue;
        }
        zero_blocks = 0;

        verify_tar_header_checksum(&header)?;
        let header_size = parse_tar_size(&header[124..136])?;
        let typeflag = header[156];

        match typeflag {
            b'x' => {
                let data = read_tar_metadata_payload(reader, header_size)?;
                parse_pax_extended_header(&data, &mut pax_path, &mut pax_size)?;
                continue;
            }
            b'g' => {
                skip_tar_payload(reader, header_size)?;
                continue;
            }
            b'L' => {
                let data = read_tar_metadata_payload(reader, header_size)?;
                let end = data.iter().position(|&b| b == 0).unwrap_or(data.len());
                let name = std::str::from_utf8(&data[..end]).map_err(|_| {
                    UpdateError::Archive("GNU longname tar header is not valid UTF-8".to_owned())
                })?;
                gnu_long_name = Some(name.to_owned());
                continue;
            }
            _ => {}
        }

        let effective_size = pax_size.take().unwrap_or(header_size);
        // Always consume both pending extended-name overrides so a GNU longname
        // never leaks onto the next entry when a PAX header also overrides path.
        let pax = pax_path.take();
        let gnu = gnu_long_name.take();
        let raw_name = pax.or(gnu).unwrap_or_else(|| parse_ustar_name(&header));
        let normalized = normalize_archive_entry_path(&raw_name)?;

        if normalized == expected_entry {
            let is_regular = typeflag == 0 || typeflag == b'0';
            if !is_regular {
                return Err(UpdateError::Archive(format!(
                    "archive entry `{expected_entry}` is not a regular file (type `{}`)",
                    typeflag as char
                )));
            }
            if effective_size > max_bytes {
                return Err(UpdateError::Archive(format!(
                    "archive entry `{expected_entry}` exceeds maximum size ({effective_size} > {max_bytes} bytes)"
                )));
            }
            let mut limited = reader.take(effective_size);
            let written = copy_bounded(&mut limited, dest_path, max_bytes)?;
            if written != effective_size {
                return Err(UpdateError::Archive(format!(
                    "truncated tar entry `{expected_entry}` (expected {effective_size} bytes, got {written})"
                )));
            }
            return Ok(written);
        }

        skip_tar_payload(reader, effective_size)?;
    }

    Err(UpdateError::Archive(format!(
        "archive did not contain expected binary `{expected_entry}`"
    )))
}

fn read_tar_header_block<R: Read>(
    reader: &mut R,
    buf: &mut [u8; TAR_BLOCK_SIZE],
) -> Result<bool, UpdateError> {
    let mut read_total = 0;
    while read_total < TAR_BLOCK_SIZE {
        let n = reader.read(&mut buf[read_total..]).map_err(|source| {
            UpdateError::Archive(format!("failed reading tar header: {source}"))
        })?;
        if n == 0 {
            if read_total == 0 {
                return Ok(false);
            }
            return Err(UpdateError::Archive(
                "unexpected EOF inside tar header block".to_owned(),
            ));
        }
        read_total += n;
    }
    Ok(true)
}

fn verify_tar_header_checksum(header: &[u8; TAR_BLOCK_SIZE]) -> Result<(), UpdateError> {
    let expected = parse_octal_u64(&header[148..156])?;
    let mut unsigned_sum = 0_u64;
    let mut signed_sum = 0_i64;
    for (idx, &byte) in header.iter().enumerate() {
        let effective = if (148..156).contains(&idx) {
            b' '
        } else {
            byte
        };
        unsigned_sum += u64::from(effective);
        signed_sum += i64::from(effective as i8);
    }
    if unsigned_sum == expected || (signed_sum >= 0 && signed_sum as u64 == expected) {
        Ok(())
    } else {
        Err(UpdateError::Archive(
            "corrupted tar header checksum".to_owned(),
        ))
    }
}

fn parse_tar_size(field: &[u8]) -> Result<u64, UpdateError> {
    if field.first().is_some_and(|&b| b & 0x80 != 0) {
        // GNU base-256 big-endian size encoding.
        let mut value = u64::from(field[0] & 0x7f);
        for &byte in &field[1..] {
            value = value
                .checked_shl(8)
                .and_then(|v| v.checked_add(u64::from(byte)))
                .ok_or_else(|| UpdateError::Archive("tar entry size overflows u64".to_owned()))?;
        }
        return Ok(value);
    }
    parse_octal_u64(field)
}

fn parse_octal_u64(field: &[u8]) -> Result<u64, UpdateError> {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    let text = std::str::from_utf8(&field[..end])
        .map_err(|_| UpdateError::Archive("non-UTF-8 numeric field in tar header".to_owned()))?
        .trim();
    if text.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(text, 8)
        .map_err(|_| UpdateError::Archive(format!("invalid octal tar field `{text}`")))
}

fn parse_ustar_name(header: &[u8; TAR_BLOCK_SIZE]) -> String {
    let name = cstr_lossy(&header[0..100]);
    let magic = &header[257..263];
    if magic == b"ustar\0" || magic == b"ustar " {
        let prefix = cstr_lossy(&header[345..500]);
        if !prefix.is_empty() {
            return format!("{prefix}/{name}");
        }
    }
    name
}

fn cstr_lossy(field: &[u8]) -> String {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    String::from_utf8_lossy(&field[..end]).into_owned()
}

fn read_tar_metadata_payload<R: Read>(reader: &mut R, size: u64) -> Result<Vec<u8>, UpdateError> {
    let len = usize::try_from(size)
        .ok()
        .filter(|&n| n <= MAX_METADATA_ENTRY_BYTES)
        .ok_or_else(|| {
            UpdateError::Archive(format!(
                "tar metadata entry exceeds limit ({size} > {MAX_METADATA_ENTRY_BYTES} bytes)"
            ))
        })?;
    let mut data = vec![0_u8; len];
    reader.read_exact(&mut data).map_err(|source| {
        UpdateError::Archive(format!("truncated tar metadata entry: {source}"))
    })?;
    skip_tar_padding(reader, size)?;
    Ok(data)
}

fn parse_pax_extended_header(
    data: &[u8],
    pax_path: &mut Option<String>,
    pax_size: &mut Option<u64>,
) -> Result<(), UpdateError> {
    let mut cursor = 0;
    while cursor < data.len() {
        let rest = &data[cursor..];
        let Some(space_rel) = rest.iter().position(|&b| b == b' ') else {
            return Err(UpdateError::Archive(
                "malformed PAX record length".to_owned(),
            ));
        };
        let len_str = std::str::from_utf8(&rest[..space_rel])
            .map_err(|_| UpdateError::Archive("non-UTF-8 PAX record length".to_owned()))?;
        let record_len: usize = len_str
            .parse()
            .map_err(|_| UpdateError::Archive(format!("invalid PAX length `{len_str}`")))?;
        if record_len < space_rel + 2 || cursor + record_len > data.len() {
            return Err(UpdateError::Archive(
                "PAX record length out of bounds".to_owned(),
            ));
        }
        let record = &rest[space_rel + 1..record_len];
        let record = record.strip_suffix(b"\n").unwrap_or(record);
        if let Some(eq) = record.iter().position(|&b| b == b'=') {
            let key = &record[..eq];
            let val = &record[eq + 1..];
            if key == b"path" {
                let path = std::str::from_utf8(val)
                    .map_err(|_| UpdateError::Archive("non-UTF-8 PAX path".to_owned()))?;
                *pax_path = Some(path.to_owned());
            } else if key == b"size" {
                let text = std::str::from_utf8(val)
                    .map_err(|_| UpdateError::Archive("non-UTF-8 PAX size".to_owned()))?;
                let parsed: u64 = text
                    .parse()
                    .map_err(|_| UpdateError::Archive(format!("invalid PAX size `{text}`")))?;
                *pax_size = Some(parsed);
            }
        }
        cursor += record_len;
    }
    Ok(())
}

fn skip_tar_payload<R: Read>(reader: &mut R, size: u64) -> Result<(), UpdateError> {
    let padded = tar_padded_size(size)?;
    let copied = io::copy(&mut reader.take(padded), &mut io::sink())
        .map_err(|source| UpdateError::Archive(format!("failed skipping tar entry: {source}")))?;
    if copied != padded {
        return Err(UpdateError::Archive(
            "unexpected EOF while skipping tar entry".to_owned(),
        ));
    }
    Ok(())
}

fn skip_tar_padding<R: Read>(reader: &mut R, size: u64) -> Result<(), UpdateError> {
    let rem = size % (TAR_BLOCK_SIZE as u64);
    if rem == 0 {
        return Ok(());
    }
    let pad = (TAR_BLOCK_SIZE as u64) - rem;
    let copied = io::copy(&mut reader.take(pad), &mut io::sink())
        .map_err(|source| UpdateError::Archive(format!("failed skipping tar padding: {source}")))?;
    if copied != pad {
        return Err(UpdateError::Archive(
            "unexpected EOF while skipping tar block padding".to_owned(),
        ));
    }
    Ok(())
}

fn tar_padded_size(size: u64) -> Result<u64, UpdateError> {
    let block = TAR_BLOCK_SIZE as u64;
    let rem = size % block;
    if rem == 0 {
        Ok(size)
    } else {
        size.checked_add(block - rem)
            .ok_or_else(|| UpdateError::Archive("tar entry padded size overflow".to_owned()))
    }
}

/// Validates and normalizes an archive entry path, rejecting traversal (`..`),
/// absolute paths, drive prefixes, and NUL bytes.
pub(super) fn normalize_archive_entry_path(raw: &str) -> Result<String, UpdateError> {
    if raw.contains('\0') {
        return Err(UpdateError::Archive(
            "archive entry path contains NUL byte".to_owned(),
        ));
    }
    let unified = raw.replace('\\', "/");
    let trimmed = unified.trim_start_matches("./");
    if trimmed.starts_with('/') {
        return Err(UpdateError::Archive(format!(
            "archive entry uses absolute path `{raw}`"
        )));
    }
    let mut parts = Vec::new();
    for part in trimmed.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." || part.contains(':') {
            return Err(UpdateError::Archive(format!(
                "archive entry uses unsafe path `{raw}`"
            )));
        }
        parts.push(part);
    }
    Ok(parts.join("/"))
}

fn copy_bounded<R: Read>(
    reader: &mut R,
    dest_path: &Path,
    max_bytes: u64,
) -> Result<u64, UpdateError> {
    let mut out = File::create(dest_path).map_err(|source| {
        UpdateError::Archive(format!(
            "failed to create staged binary {}: {source}",
            dest_path.display()
        ))
    })?;
    let mut buf = [0_u8; 32 * 1024];
    let mut total = 0_u64;
    loop {
        let n = reader.read(&mut buf).map_err(|source| {
            UpdateError::Archive(format!("failed decompressing binary: {source}"))
        })?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        if total > max_bytes {
            return Err(UpdateError::Archive(format!(
                "decompressed binary exceeds maximum allowed size ({max_bytes} bytes)"
            )));
        }
        out.write_all(&buf[..n]).map_err(|source| {
            UpdateError::Archive(format!(
                "failed writing staged binary {}: {source}",
                dest_path.display()
            ))
        })?;
    }
    out.flush().map_err(|source| {
        UpdateError::Archive(format!(
            "failed flushing staged binary {}: {source}",
            dest_path.display()
        ))
    })?;
    Ok(total)
}
