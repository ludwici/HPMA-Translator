use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    fmt::Write as _,
    fs::{self, File},
    io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write},
    path::Path,
};
use zip::ZipArchive;
use crate::progress::{self, Reporter};

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

#[derive(Debug, Clone, Copy)]
struct Entry {
    id: u32,
    offset: u32,
    packed: u32,
    plain: u32,
    flags: u32,
}

fn word(b: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(b[offset..offset + 4].try_into().unwrap())
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn skip(reader: &mut impl Read, len: u64, label: &str, progress: &mut Reporter<'_>) -> io::Result<()> {
    progress::copy(reader, &mut io::sink(), len, label, progress)
}

fn index(mut input: impl Read, size: u64, label: &str, progress: &mut Reporter<'_>) -> Result<([u8; 24], Vec<u8>, Vec<Entry>)> {
    let mut header = [0u8; 24];
    input.read_exact(&mut header)?;
    if &header[..4] != b"NXPK" {
        return Err(invalid("Not NXPK").into());
    }
    let (offset, bytes) = index_bounds(&header, size)?;
    skip(&mut input, offset - 24, label, progress)?;
    progress(&format!("{label} — чтение индекса"), 0, 0);
    read_rows(input, header, offset, bytes)
}

fn index_bounds(header: &[u8; 24], size: u64) -> Result<(u64, u64)> {
    if &header[..4] != b"NXPK" {
        return Err(invalid("Not NXPK").into());
    }
    let count = word(header, 4) as u64;
    let offset = word(header, 20) as u64;
    let bytes = count * 28;
    if count > 2_000_000 || offset < 24 || offset + bytes != size {
        return Err(invalid("Unsupported index layout (expected 28-byte records at EOF)").into());
    }
    Ok((offset, bytes))
}

fn read_rows(mut input: impl Read, header: [u8; 24], offset: u64, bytes: u64) -> Result<([u8; 24], Vec<u8>, Vec<Entry>)> {
    let mut data = vec![0; bytes as usize];
    input.read_exact(&mut data)?;
    let mut entries = Vec::with_capacity((bytes / 28) as usize);
    for row in data.chunks_exact(28) {
        let entry = Entry { id: word(row, 0), offset: word(row, 4), packed: word(row, 8), plain: word(row, 12), flags: word(row, 24) };
        if entry.offset < 24 || u64::from(entry.offset) + u64::from(entry.packed) > offset {
            return Err(invalid("Entry points outside archive payload").into());
        }
        entries.push(entry);
    }
    Ok((header, data, entries))
}

fn index_seek(mut input: impl Read + Seek, size: u64) -> Result<([u8; 24], Vec<u8>, Vec<Entry>)> {
    let mut header = [0u8; 24];
    input.read_exact(&mut header)?;
    let (offset, bytes) = index_bounds(&header, size)?;
    input.seek(SeekFrom::Start(offset))?;
    read_rows(input, header, offset, bytes)
}

fn archive_index(zip: &mut ZipArchive<BufReader<File>>, name: &str, label: &str, progress: &mut Reporter<'_>) -> Result<([u8; 24], Vec<u8>, Vec<Entry>)> {
    let (size, stored) = {
        let file = zip.by_name(name)?;
        (file.size(), file.compression() == zip::CompressionMethod::Stored && !file.encrypted() && file.compressed_size() == file.size())
    };
    if stored {
        progress(&format!("{label} — прямое чтение индекса"), 0, 0);
        index_seek(zip.by_name_seek(name)?, size)
    } else {
        index(zip.by_name(name)?, size, label, progress)
    }
}

pub(crate) fn murmur(data: &[u8], seed: u32) -> u32 {
    let mix = |k: u32| k.wrapping_mul(0xcc9e2d51).rotate_left(15).wrapping_mul(0x1b873593);
    let mut h = seed;
    let mut chunks = data.chunks_exact(4);
    for c in &mut chunks {
        h ^= mix(u32::from_le_bytes(c.try_into().unwrap()));
        h = h.rotate_left(13).wrapping_mul(5).wrapping_add(0xe6546b64);
    }
    let tail = chunks.remainder();
    if !tail.is_empty() {
        let mut bytes = [0; 4];
        bytes[..tail.len()].copy_from_slice(tail);
        h ^= mix(u32::from_le_bytes(bytes));
    }
    h ^= data.len() as u32;
    h ^= h >> 16;
    h = h.wrapping_mul(0x85ebca6b);
    h ^= h >> 13;
    h = h.wrapping_mul(0xc2b2ae35);
    h ^ (h >> 16)
}

fn english_paths(db: &[u8]) -> BTreeSet<String> {
    String::from_utf8_lossy(db).lines().filter_map(|line| {
        let path = line.split_once(' ')?.1;
        let normalized = path.replace('/', "\\").to_ascii_lowercase();
        let name = normalized.strip_prefix("dbx_new\\language_")?;
        let (stem, ext) = name.rsplit_once('.')?;
        if !matches!(ext, "dbxz" | "dbxhz") {
            return None;
        }
        let (_, suffix) = stem.split_once("_os_en")?;
        if suffix.is_empty() || suffix.strip_prefix('_').is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())) {
            Some(path.to_owned())
        } else {
            None
        }
    }).collect()
}

fn variants(path: &str) -> Vec<(String, String)> {
    let back = path.replace('/', "\\");
    let slash = path.replace('\\', "/");
    let name = slash.rsplit('/').next().unwrap_or(&slash);
    vec![
        ("backslash".into(), back.clone()),
        ("slash".into(), slash.clone()),
        ("basename".into(), name.into()),
        ("res-backslash".into(), format!("res\\{back}")),
        ("res-slash".into(), format!("res/{slash}")),
    ]
}

pub fn locate(zip: &mut ZipArchive<BufReader<File>>, db: &[u8], folder: &Path, progress: &mut Reporter<'_>) -> Result<String> {
    progress("Поиск путей английских таблиц в resdb", 0, 0);
    let paths = english_paths(db);
    let mut report = String::new();
    writeln!(report, "HPMA localization index probe\nEnglish table paths: {}", paths.len())?;
    let mut guesses: BTreeMap<u32, Vec<String>> = BTreeMap::new();
    for path in &paths {
        writeln!(report, "{path}")?;
        for (variant, value) in variants(path) {
            let bytes = value.as_bytes();
            for (algorithm, id) in [
                ("murmur-9747b28c", murmur(bytes, 0x9747b28c)),
                ("murmur-0", murmur(bytes, 0)),
                ("crc32", crc32fast::hash(bytes)),
                ("xxh32-0", xxhash_rust::xxh32::xxh32(bytes, 0)),
                ("xxh32-163", xxhash_rust::xxh32::xxh32(bytes, 163)),
            ] {
                guesses.entry(id).or_default().push(format!("{path}\t{algorithm}\t{variant}"));
            }
        }
    }
    let names: Vec<String> = zip.file_names().filter(|name| name.to_ascii_lowercase().ends_with(".npk")).map(str::to_owned).collect();
    let mut matches = 0usize;
    let mut parsed = 0usize;
    for (n, name) in names.iter().enumerate() {
        let label = format!("Архив {}/{}: {name}", n + 1, names.len());
        progress(&label, 0, 0);
        writeln!(report, "\n=== {name} ===")?;
        let result = archive_index(zip, name, &label, progress);
        let (header, data, entries) = match result {
            Ok(value) => value,
            Err(e) => {
                writeln!(report, "Index not parsed: {e}")?;
                continue;
            }
        };
        parsed += 1;
        let mut dump = File::create(folder.join(format!("index_{n:02}.bin")))?;
        dump.write_all(&header)?;
        dump.write_all(&data)?;
        writeln!(report, "Index file: index_{n:02}.bin (24-byte header + 28-byte records)\nEntries: {}", entries.len())?;
        let mut flags = BTreeMap::<u32, usize>::new();
        let mut candidates = Vec::new();
        for (i, entry) in entries.iter().enumerate() {
            if i % 1024 == 0 { progress(&format!("{label} — поиск совпадений"), i as u64, entries.len() as u64); }
            *flags.entry(entry.flags).or_default() += 1;
            if let Some(labels) = guesses.get(&entry.id) {
                for label in labels {
                    writeln!(report, "Candidate {:08X} offset={} packed={} plain={} flags={:08X}\t{label}", entry.id, entry.offset, entry.packed, entry.plain, entry.flags)?;
                }
                candidates.push(*entry);
            }
        }
        for (flag, count) in flags {
            writeln!(report, "Flags {flag:08X}: {count}")?;
        }
        matches += candidates.len();
        // Export candidate payloads as raw bytes; a hash match is not proof of identity.
        candidates.sort_by_key(|e| e.offset);
        if !candidates.is_empty() {
            let mut input = zip.by_name(name)?;
            let mut position = 0u64;
            let mut remaining = 64 * 1024 * 1024u64;
            for (i, entry) in candidates.iter().enumerate() {
                let offset = u64::from(entry.offset);
                let length = u64::from(entry.packed);
                if offset < position || length > remaining || length == 0 {
                    writeln!(report, "Candidate {i} skipped (overlap or extraction budget)")?;
                    continue;
                }
                let operation = format!("{label} — ресурс {}/{} ({:08X})", i + 1, candidates.len(), entry.id);
                skip(&mut input, offset - position, &format!("{operation} — переход к данным"), progress)?;
                let filename = format!("candidate_{n:02}_{i:03}_{:08X}.bin", entry.id);
                let mut out = File::create(folder.join(&filename))?;
                progress::copy(&mut input, &mut out, length, &operation, progress)?;
                position = offset + length;
                remaining -= length;
                writeln!(report, "Raw candidate: {filename}")?;
            }
        }
        fs::write(folder.join("localization_report.txt"), &report)?;
    }
    progress("Сохранение отчёта локализации", 0, 0);
    writeln!(report, "\nParsed archives: {parsed}/{}\nCandidate entries (unverified): {matches}", names.len())?;
    fs::write(folder.join("localization_report.txt"), report)?;
    Ok(format!("Архивов прочитано: {parsed}/{}. Кандидатов: {matches}.", names.len()))
}

// Verified against HPMA global ally22154: backslash paths, Murmur3 seed 0x9747b28c.
pub fn read_english_tables(zip: &mut ZipArchive<BufReader<File>>, db: &[u8], progress: &mut Reporter<'_>) -> Result<BTreeMap<String, Vec<u8>>> {
    let paths = english_paths(db);
    if paths.is_empty() {
        return Err(invalid("No English localization paths in resdb").into());
    }
    let mut ids = BTreeMap::new();
    for path in paths {
        let id = murmur(path.replace('/', "\\").as_bytes(), 0x9747b28c);
        if ids.insert(id, path).is_some() {
            return Err(invalid("Localization ID collision").into());
        }
    }
    let name = "assets/res.npk";
    let (_, _, entries) = archive_index(zip, name, "Чтение индекса res.npk", progress)?;
    let mut selected: Vec<_> = entries.into_iter().filter(|e| ids.contains_key(&e.id)).collect();
    selected.sort_by_key(|e| e.offset);
    let found: BTreeSet<_> = selected.iter().map(|e| e.id).collect();
    if selected.len() != ids.len() || found.len() != ids.len() {
        return Err(invalid("Missing or duplicated localization resources in res.npk").into());
    }
    let stored = {
        let input = zip.by_name(name)?;
        input.compression() == zip::CompressionMethod::Stored && !input.encrypted() && input.compressed_size() == input.size()
    };
    if stored {
        let mut input = zip.by_name_seek(name)?;
        return read_selected(&selected, &ids, progress, |offset, _, length, label, progress| {
            input.seek(SeekFrom::Start(offset))?;
            let mut raw = Vec::with_capacity(length as usize);
            progress::copy(&mut input, &mut raw, length, label, progress)?;
            Ok(raw)
        });
    }
    let mut input = zip.by_name(name)?;
    read_selected(&selected, &ids, progress, |offset, position, length, label, progress| {
        skip(&mut input, offset - position, &format!("{label} — переход к данным"), progress)?;
        let mut raw = Vec::with_capacity(length as usize);
        progress::copy(&mut input, &mut raw, length, label, progress)?;
        Ok(raw)
    })
}

fn read_selected(
    selected: &[Entry],
    ids: &BTreeMap<u32, String>,
    progress: &mut Reporter<'_>,
    mut read: impl FnMut(u64, u64, u64, &str, &mut Reporter<'_>) -> Result<Vec<u8>>,
) -> Result<BTreeMap<String, Vec<u8>>> {
    let mut position = 0u64;
    let mut tables = BTreeMap::new();
    for (i, entry) in selected.iter().enumerate() {
        let path = &ids[&entry.id];
        let label = format!("Таблица {}/{}: {path}", i + 1, selected.len());
        let offset = u64::from(entry.offset);
        let length = u64::from(entry.packed);
        if offset < position || length > 64 * 1024 * 1024 || entry.flags != 0x00010000 || entry.packed != entry.plain {
            return Err(invalid("Unsupported localization NXPK entry").into());
        }
        let raw = read(offset, position, length, &label, progress)?;
        position = offset + length;
        progress(&format!("{label} — декодирование"), 0, 0);
        let decoded = decode_dbx(raw)?;
        tables.insert(path.replace('/', "\\").to_ascii_lowercase(), decoded);
    }
    Ok(tables)
}

// The first 128 bytes use the HPMA variant of the NXPK mode-1 transform.
// These DBX resources contain a zlib stream after that transform.
fn decode_dbx(mut data: Vec<u8>) -> Result<Vec<u8>> {
    for (i, byte) in data.iter_mut().take(128).enumerate() {
        *byte ^= 6u8.wrapping_add(i as u8);
    }
    let limit = 64 * 1024 * 1024u64;
    let mut decoder = flate2::read::ZlibDecoder::new(data.as_slice());
    let mut decoded = Vec::new();
    (&mut decoder).take(limit + 1).read_to_end(&mut decoded)?;
    if decoded.len() as u64 > limit || decoder.total_in() != data.len() as u64 {
        return Err(invalid("Invalid or oversized DBX zlib stream").into());
    }
    Ok(decoded)
}

fn encode_dbx(data: &[u8]) -> Result<(Vec<u8>, u32, u32)> {
    let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    enc.write_all(data)?;
    let mut raw = enc.finish()?;
    let plain_hash = murmur(&raw, 0x9747b28c);
    for (i, byte) in raw.iter_mut().take(128).enumerate() {
        *byte ^= 6u8.wrapping_add(i as u8);
    }
    let packed_hash = murmur(&raw, 0x9747b28c);
    Ok((raw, packed_hash, plain_hash))
}

fn set_word(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn align4(n: u64) -> u64 {
    (n + 3) & !3
}

pub fn rebuild(
    zip: &mut ZipArchive<BufReader<File>>,
    changed: &BTreeMap<String, Vec<u8>>,
    output: &mut File,
    progress: &mut Reporter<'_>,
) -> Result<()> {
    let (mut header, mut rows, entries) = archive_index(zip, "assets/res.npk", "Чтение индекса res.npk для пересборки", progress)?;
    let mut output = BufWriter::with_capacity(1024 * 1024, output);
    let old_index = word(&header, 20) as u64;
    let mut replacements = BTreeMap::new();
    for (name, plain) in changed {
        let id = murmur(name.as_bytes(), 0x9747b28c);
        if replacements.insert(id, plain).is_some() {
            return Err(invalid("Replacement hash collision").into());
        }
    }
    let mut order: Vec<_> = entries.iter().enumerate().collect();
    order.sort_by_key(|(_, entry)| entry.offset);
    let mut input = zip.by_name("assets/res.npk")?;
    let mut source_header = [0u8; 24];
    input.read_exact(&mut source_header)?;
    output.write_all(&source_header)?;
    let mut old_position = 24u64;
    let mut new_position = 24u64;
    for (i, (row_id, entry)) in order.iter().enumerate() {
        let offset = u64::from(entry.offset);
        let length = u64::from(entry.packed);
        if offset != align4(old_position) {
            return Err(invalid("Unsupported NXPK payload layout").into());
        }
        let old_padding = (offset - old_position) as usize;
        let mut padding = [0u8; 3];
        input.read_exact(&mut padding[..old_padding])?;
        let aligned = align4(new_position);
        let new_padding = (aligned - new_position) as usize;
        if old_padding == new_padding {
            output.write_all(&padding[..old_padding])?;
        } else {
            output.write_all(&[0u8; 3][..new_padding])?;
        }
        new_position = aligned;
        let row = &mut rows[*row_id * 28..(*row_id + 1) * 28];
        set_word(row, 4, u32::try_from(new_position)?);
        if let Some(plain) = replacements.remove(&entry.id) {
            if entry.flags != 0x00010000 || entry.packed != entry.plain || length > 64 * 1024 * 1024 {
                return Err(invalid("Unsupported replacement NXPK record").into());
            }
            let mut original = vec![0u8; length as usize];
            input.read_exact(&mut original)?;
            let original_hash = murmur(&original, 0x9747b28c);
            for (j, byte) in original.iter_mut().take(128).enumerate() {
                *byte ^= 6u8.wrapping_add(j as u8);
            }
            if original_hash != word(row, 16) || murmur(&original, 0x9747b28c) != word(row, 20) {
                return Err(invalid("Unrecognized original NXPK checksum").into());
            }
            let (raw, packed_hash, plain_hash) = encode_dbx(plain)?;
            if decode_dbx(raw.clone())? != *plain {
                return Err(invalid("NXPK resource round-trip mismatch").into());
            }
            let size = u32::try_from(raw.len())?;
            set_word(row, 8, size);
            set_word(row, 12, size);
            set_word(row, 16, packed_hash);
            set_word(row, 20, plain_hash);
            output.write_all(&raw)?;
            new_position += u64::from(size);
        } else {
            let copied = io::copy(&mut (&mut input).take(length), &mut output)?;
            if copied != length {
                return Err(invalid("Truncated original NXPK payload").into());
            }
            new_position += length;
        }
        old_position = offset + length;
        if i % 64 == 0 {
            progress("Пересборка res.npk", old_position, old_index);
        }
    }
    if !replacements.is_empty() || old_index != align4(old_position) {
        return Err(invalid("Missing replacements or unexpected NXPK index offset").into());
    }
    let mut padding = [0u8; 3];
    input.read_exact(&mut padding[..(old_index - old_position) as usize])?;
    let new_index = align4(new_position);
    output.write_all(&[0u8; 3][..(new_index - new_position) as usize])?;
    output.write_all(&rows)?;
    set_word(&mut header, 20, u32::try_from(new_index)?);
    output.seek(SeekFrom::Start(0))?;
    output.write_all(&header)?;
    output.flush()?;
    let output = output.into_inner().map_err(|error| error.into_error())?;
    output.seek(SeekFrom::Start(0))?;
    progress("Проверка нового индекса NXPK", 0, 0);
    let size = output.metadata()?.len();
    let (_, _, actual) = index_seek(&mut *output, size)?;
    if actual.len() != entries.len() {
        return Err(invalid("NXPK index count mismatch").into());
    }
    output.seek(SeekFrom::Start(0))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encoded_checksums_match_payload() {
        let (raw, a, b) = encode_dbx(b"example").unwrap();
        assert_eq!(murmur(&raw, 0x9747b28c), a);
        let mut plain = raw.clone();
        for (i, byte) in plain.iter_mut().take(128).enumerate() {
            *byte ^= 6u8.wrapping_add(i as u8);
        }
        assert_eq!(murmur(&plain, 0x9747b28c), b);
        assert_eq!(decode_dbx(raw).unwrap(), b"example");
    }

    #[test]
    fn dbx_outer_layer_roundtrip() {
        use std::io::Write;
        let plain = b"synthetic localization table";
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(plain).unwrap();
        let mut raw = enc.finish().unwrap();
        for (i, byte) in raw.iter_mut().take(128).enumerate() {
            *byte ^= 6u8.wrapping_add(i as u8);
        }
        assert_eq!(decode_dbx(raw).unwrap(), plain);
        assert!(decode_dbx(vec![1, 2, 3, 4]).is_err());
    }

    #[test]
    fn murmur_known_vectors() {
        assert_eq!(murmur(b"", 0), 0);
        assert_eq!(murmur(b"foo", 0), 0xf6a5c420);
    }

    #[test]
    fn reads_small_index() {
        let mut data = b"NXPK".to_vec();
        for value in [1u32, 0, 0, 0, 27] {
            data.extend(value.to_le_bytes());
        }
        data.extend(b"abc");
        for value in [123u32, 24, 3, 3, 0, 0, 0] {
            data.extend(value.to_le_bytes());
        }
        let (_, _, entries) = index(data.as_slice(), data.len() as u64, "test", &mut |_, _, _| {}).unwrap();
        assert_eq!(entries[0].id, 123);
        assert_eq!(entries[0].offset, 24);
        let (_, _, seek_entries) = index_seek(io::Cursor::new(&data), data.len() as u64).unwrap();
        assert_eq!(seek_entries[0].id, entries[0].id);
        assert!(index(data.as_slice(), 0, "test", &mut |_, _, _| {}).is_err());
    }

    #[test]
    fn selects_english_tables_only() {
        let db = b"0 dbx_new\\language_text_os_en.dbxz\n0 dbx_new\\language_text_os_en_1.dbxz\n0 dbx_new\\language_text_os_jp.dbxz\n0 dbx_new\\language_text_os_en_extra.dbxz\n";
        assert_eq!(english_paths(db).len(), 2);
    }
}
