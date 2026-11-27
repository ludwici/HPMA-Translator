use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    fmt::Write as _,
    fs::{self, File},
    io::{self, Read, Write},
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
    let count = word(&header, 4) as u64;
    let offset = word(&header, 20) as u64;
    let bytes = count * 28;
    if count > 2_000_000 || offset < 24 || offset + bytes != size {
        return Err(invalid("Unsupported index layout (expected 28-byte records at EOF)").into());
    }
    skip(&mut input, offset - 24, label, progress)?;
    progress(&format!("{label} — чтение индекса"), 0, 0);
    let mut data = vec![0; bytes as usize];
    input.read_exact(&mut data)?;
    let mut entries = Vec::with_capacity(count as usize);
    for row in data.chunks_exact(28) {
        let entry = Entry { id: word(row, 0), offset: word(row, 4), packed: word(row, 8), plain: word(row, 12), flags: word(row, 24) };
        if entry.offset < 24 || u64::from(entry.offset) + u64::from(entry.packed) > offset {
            return Err(invalid("Entry points outside archive payload").into());
        }
        entries.push(entry);
    }
    Ok((header, data, entries))
}

fn murmur(data: &[u8], seed: u32) -> u32 {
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

pub fn locate(zip: &mut ZipArchive<File>, db: &[u8], folder: &Path, progress: &mut Reporter<'_>) -> Result<String> {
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
        let result = {
            let file = zip.by_name(name)?;
            let size = file.size();
            index(file, size, &label, progress)
        };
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

#[cfg(test)]
mod tests {
    use super::*;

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
        assert!(index(data.as_slice(), 0, "test", &mut |_, _, _| {}).is_err());
    }

    #[test]
    fn selects_english_tables_only() {
        let db = b"0 dbx_new\\language_text_os_en.dbxz\n0 dbx_new\\language_text_os_en_1.dbxz\n0 dbx_new\\language_text_os_jp.dbxz\n0 dbx_new\\language_text_os_en_extra.dbxz\n";
        assert_eq!(english_paths(db).len(), 2);
    }
}
