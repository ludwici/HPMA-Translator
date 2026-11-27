use std::{
    collections::BTreeMap,
    error::Error,
    fmt::Write as _,
    fs::{self, File},
    io::{self, BufReader, BufWriter, Read},
    path::{Path, PathBuf},
};
use zip::ZipArchive;
use crate::progress::{self, Reporter};

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;
const CONFIGS: &[&str] = &["assets/config.json", "assets/neox.xml", "assets/filelist.txt", "assets/res/resdb"];
const EXTRACT: &[&str] = &["assets/config.json", "assets/neox.xml", "assets/filelist.txt", "assets/res/resdb", "assets/script.npk"];
const RUSSIAN: &str = "АБВГДЕЁЖЗИЙКЛМНОПРСТУФХЦЧШЩЪЫЬЭЮЯабвгдеёжзийклмнопрстуфхцчшщъыьэюя";

fn archive(path: &Path) -> Result<ZipArchive<BufReader<File>>> {
    Ok(ZipArchive::new(BufReader::with_capacity(1024 * 1024, File::open(path)?))?)
}

fn read_limited(reader: impl Read, limit: u64) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    reader.take(limit + 1).read_to_end(&mut data)?;
    if data.len() as u64 > limit {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "Resource exceeds size limit").into());
    }
    Ok(data)
}

fn is_font(name: &str) -> bool {
    name.starts_with("assets/") && matches!(extension(name).as_str(), "ttf" | "otf")
}

fn extension(name: &str) -> String {
    Path::new(name).extension().and_then(|e| e.to_str()).unwrap_or("[none]").to_ascii_lowercase()
}

fn is_candidate(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    name.starts_with("assets/") && (
        matches!(extension(name).as_str(), "npk" | "nxpk" | "json" | "xml" | "txt" | "dat" | "lua" | "py" | "pyc" | "ttf" | "otf")
        || ["locale", "localiz", "language", "resdb", "script"].iter().any(|s| lower.contains(s))
    ) || name == "lib/arm64-v8a/libclient.so"
}

pub fn scan(path: &Path, progress: &mut Reporter<'_>) -> Result<String> {
    progress("Открытие APK", 0, 0);
    let mut zip = archive(path)?;
    let mut report = String::new();
    let mut entries = Vec::new();
    let mut types: BTreeMap<String, (usize, u64)> = BTreeMap::new();
    let mut dirs: BTreeMap<String, (usize, u64)> = BTreeMap::new();
    let mut total = 0u64;
    writeln!(report, "HPMA APK REPORT\nAPK: {}\nAPK size: {} bytes", path.display(), fs::metadata(path)?.len())?;
    let entry_count = zip.len() as u64;
    for i in 0..zip.len() {
        if i % 32 == 0 { progress("Чтение списка файлов APK", i as u64, entry_count); }
        let file = zip.by_index(i)?;
        if file.is_dir() {
            continue;
        }
        let name = file.name().to_owned();
        let size = file.size();
        total = total.saturating_add(size);
        let entry = types.entry(extension(&name)).or_default();
        entry.0 += 1;
        entry.1 += size;
        let parts: Vec<_> = name.split('/').collect();
        for n in 1..parts.len().min(4) {
            let entry = dirs.entry(parts[..n].join("/")).or_default();
            entry.0 += 1;
            entry.1 += size;
        }
        entries.push((name, size, i));
    }
    progress("Формирование статистики APK", entry_count, entry_count);
    writeln!(report, "Files: {}\nUncompressed bytes: {total}\n\n=== EXTENSIONS ===", entries.len())?;
    let mut types: Vec<_> = types.into_iter().collect();
    types.sort_by_key(|(_, (_, size))| std::cmp::Reverse(*size));
    for (name, (count, size)) in types {
        writeln!(report, "{count}\t{size}\t{name}")?;
    }
    writeln!(report, "\n=== FOLDERS ===")?;
    for (name, (count, size)) in dirs {
        writeln!(report, "{count}\t{size}\t{name}/")?;
    }
    entries.sort_by_key(|(_, size, _)| std::cmp::Reverse(*size));
    writeln!(report, "\n=== LARGEST FILES ===")?;
    for (name, size, _) in entries.iter().take(80) {
        writeln!(report, "{size}\t{name}")?;
    }
    writeln!(report, "\n=== CANDIDATES ===")?;
    for (name, size, _) in entries.iter().filter(|(name, _, _)| is_candidate(name)) {
        writeln!(report, "{size}\t{name}")?;
    }
    writeln!(report, "\n=== NPK HEADERS ===")?;
    let archives: Vec<_> = entries.iter().filter(|(name, _, _)| matches!(extension(name).as_str(), "npk" | "nxpk")).collect();
    for (i, (name, _, index)) in archives.iter().copied().enumerate() {
        progress(&format!("Заголовок NPK {}/{}: {name}", i + 1, archives.len()), i as u64, archives.len() as u64);
        let mut data = Vec::new();
        match zip.by_index(*index).map_err(io::Error::other).and_then(|f| f.take(128).read_to_end(&mut data)) {
            Ok(_) => writeln!(report, "{name}\t{}", data.iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(" "))?,
            Err(e) => writeln!(report, "{name}\tERROR: {e}")?,
        }
    }
    writeln!(report, "\n=== FONT CYRILLIC COVERAGE ===")?;
    let fonts: Vec<_> = entries.iter().filter(|(name, _, _)| is_font(name)).collect();
    for (i, (name, _, index)) in fonts.iter().copied().enumerate() {
        progress(&format!("Проверка шрифта {}/{}: {name}", i + 1, fonts.len()), i as u64, fonts.len() as u64);
        match zip.by_index(*index).map_err(|e| -> Box<dyn Error + Send + Sync> { Box::new(e) }).and_then(|file| read_limited(file, 64 * 1024 * 1024)) {
            Ok(data) => match ttf_parser::Face::parse(&data, 0) {
                Ok(face) => {
                    let missing: String = RUSSIAN.chars().filter(|&c| face.glyph_index(c).is_none()).collect();
                    writeln!(report, "{name}\t{}/66\tMissing: {missing}", 66 - missing.chars().count())?;
                }
                Err(e) => writeln!(report, "{name}\tFONT ERROR: {e:?}")?,
            },
            Err(e) => writeln!(report, "{name}\tERROR: {e}")?,
        }
    }
    writeln!(report, "\n=== CONFIG FILES ===")?;
    for name in CONFIGS.iter().filter(|&&name| name != "assets/res/resdb") {
        progress(&format!("Чтение конфигурации: {name}"), 0, 0);
        if let Ok(file) = zip.by_name(name) {
            match read_limited(file, 1024 * 1024) {
                Ok(data) => writeln!(report, "\n--- {name} ---\n{}", String::from_utf8_lossy(&data))?,
                Err(e) => writeln!(report, "{name}\tERROR: {e}")?,
            }
        }
    }
    progress("Чтение и распаковка resdb", 0, 0);
    if let Ok(file) = zip.by_name("assets/res/resdb") {
        let data = read_limited(file, 64 * 1024 * 1024)?;
        writeln!(report, "\n=== RESDB ===\nHeader: {:02X?}", &data[..data.len().min(32)])?;
        match unpack_ccz(&data) {
            Ok(unpacked) => {
                writeln!(report, "CCZ decoded: {} bytes", unpacked.len())?;
                for s in unpacked.split(|b| !(32..=126).contains(b)).filter(|s| s.len() >= 5) {
                    let s = String::from_utf8_lossy(s);
                    let lower = s.to_ascii_lowercase();
                    if ["localiz", "locale", "language", "lang_", "translate"].iter().any(|x| lower.contains(x)) {
                        writeln!(report, "{}", s.chars().take(500).collect::<String>())?;
                    }
                }
            }
            Err(e) => writeln!(report, "CCZ not decoded: {e}")?,
        }
    }
    progress("Формирование итогового отчёта", 0, 0);
    writeln!(report, "\n=== FULL INVENTORY ===")?;
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    for (name, size, _) in entries {
        writeln!(report, "{size}\t{name}")?;
    }
    Ok(report)
}

fn unpack_ccz(data: &[u8]) -> Result<Vec<u8>> {
    if data.len() < 16 || &data[..4] != b"CCZ!" || data[4..6] != [0, 0] {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "Not a standard zlib CCZ header").into());
    }
    let size = u32::from_be_bytes(data[12..16].try_into()?) as usize;
    let unpacked = read_limited(flate2::read::ZlibDecoder::new(&data[16..]), 64 * 1024 * 1024)?;
    if unpacked.len() != size {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "CCZ length mismatch").into());
    }
    Ok(unpacked)
}

fn unique_folder(parent: &Path) -> Result<PathBuf> {
    unique_named_folder(parent, "hpma_probe")
}

fn unique_named_folder(parent: &Path, prefix: &str) -> Result<PathBuf> {
    for n in 0..10000 {
        let name = if n == 0 { prefix.to_string() } else { format!("{prefix}_{n}") };
        let path = parent.join(name);
        match fs::create_dir(&path) {
            Ok(()) => return Ok(path),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Err(io::Error::new(io::ErrorKind::AlreadyExists, "No free output folder name").into())
}

pub fn extract(path: &Path, parent: &Path, progress: &mut Reporter<'_>) -> Result<String> {
    progress("Открытие APK", 0, 0);
    let mut zip = archive(path)?;
    let folder = unique_folder(parent)?;
    let mut report = String::new();
    let mut count = 0;
    for (i, name) in EXTRACT.iter().enumerate() {
        let operation = format!("Извлечение {}/{}: {name}", i + 1, EXTRACT.len());
        progress(&operation, 0, 0);
        match zip.by_name(name) {
            Ok(mut input) => {
                let filename = Path::new(name).file_name().ok_or_else(|| io::Error::other("Invalid filename"))?;
                let output = folder.join(filename);
                let size = input.size();
                progress::copy(&mut input, &mut File::create(&output)?, size, &operation, progress)?;
                count += 1;
                writeln!(report, "Extracted {name}")?;
                if *name == "assets/res/resdb" {
                    progress("Распаковка resdb", 0, 0);
                    match read_limited(File::open(&output)?, 64 * 1024 * 1024).and_then(|bytes| unpack_ccz(&bytes)) {
                        Ok(data) => {
                            fs::write(folder.join("resdb_unpacked.bin"), data)?;
                            writeln!(report, "Decoded resdb")?;
                        }
                        Err(e) => writeln!(report, "resdb not decoded: {e}")?,
                    }
                }
            }
            Err(zip::result::ZipError::FileNotFound) => writeln!(report, "Missing {name}")?,
            Err(e) => return Err(e.into()),
        }
    }
    progress("Сохранение отчёта извлечения", 0, 0);
    fs::write(folder.join("extraction_report.txt"), report)?;
    Ok(format!("Извлечено файлов: {count}. Папка: {}", folder.display()))
}

pub fn locate(path: &Path, parent: &Path, progress: &mut Reporter<'_>) -> Result<String> {
    progress("Открытие APK", 0, 0);
    let mut zip = archive(path)?;
    progress("Распаковка индекса ресурсов resdb", 0, 0);
    let data = read_limited(zip.by_name("assets/res/resdb")?, 64 * 1024 * 1024)?;
    let db = unpack_ccz(&data)?;
    let folder = unique_named_folder(parent, "hpma_localization")?;
    let result = crate::nxpk::locate(&mut zip, &db, &folder, progress)?;
    Ok(format!("{} Папка: {}", result, folder.display()))
}

pub fn export_texts(path: &Path, parent: &Path, progress: &mut Reporter<'_>) -> Result<String> {
    progress("Открытие APK", 0, 0);
    let mut zip = archive(path)?;
    progress("Распаковка индекса ресурсов resdb", 0, 0);
    let data = read_limited(zip.by_name("assets/res/resdb")?, 64 * 1024 * 1024)?;
    let db = unpack_ccz(&data)?;
    let tables = crate::nxpk::read_english_tables(&mut zip, &db, progress)?;
    let folder = unique_named_folder(parent, "hpma_texts")?;
    let count = crate::localization::export(&tables, &folder, progress)?;
    Ok(format!("Экспортировано записей: {count}. Папка: {}", folder.display()))
}

fn signature_entry(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    let Some(base) = upper.strip_prefix("META-INF/") else { return false; };
    !base.contains('/') && (base == "MANIFEST.MF" || base.ends_with(".SF") || base.ends_with(".RSA") || base.ends_with(".DSA") || base.ends_with(".EC") || base.starts_with("SIG-"))
}

pub fn patch(path: &Path, translations: &Path, parent: &Path, progress: &mut Reporter<'_>) -> Result<String> {
    use zip::write::SimpleFileOptions;
    progress("Открытие оригинального APK", 0, 0);
    let mut zip = archive(path)?;
    let data = read_limited(zip.by_name("assets/res/resdb")?, 64 * 1024 * 1024)?;
    let db = unpack_ccz(&data)?;
    let tables = crate::nxpk::read_english_tables(&mut zip, &db, progress)?;
    let (changed, count) = crate::localization::import(&tables, translations, progress)?;
    let mut npk = tempfile::tempfile_in(parent)?;
    crate::nxpk::rebuild(&mut zip, &changed, &mut npk, progress)?;
    let folder = unique_named_folder(parent, "hpma_patched")?;
    let mut temporary = tempfile::NamedTempFile::new_in(&folder)?;
    {
        use std::{cell::{Cell, RefCell}, io::Write, time::{Duration, Instant}};
        let total = zip.len();
        let npk_size = npk.metadata()?.len();
        let mut bytes_total = npk_size;
        for i in 0..total {
            let input = zip.by_index_raw(i)?;
            if !signature_entry(input.name()) && input.name() != "assets/res.npk" {
                bytes_total = bytes_total.checked_add(input.compressed_size()).ok_or_else(|| io::Error::other("APK size overflow"))?;
            }
        }
        let done = Cell::new(0u64);
        let active = Cell::new(false);
        let label = RefCell::new(String::new());
        let last = Cell::new(Instant::now());
        let report = RefCell::new(&mut *progress);
        let emit = |current: u64| {
            let message = format!("{} — {:.1}/{:.1} МиБ", label.borrow(), current as f64 / 1048576.0, bytes_total as f64 / 1048576.0);
            (*report.borrow_mut())(&message, current, bytes_total);
            last.set(Instant::now());
        };
        let source = BufReader::with_capacity(1024 * 1024, File::open(path)?);
        let tracked = progress::TrackedReader::new(source, |n| {
            if active.get() {
                done.set(done.get().saturating_add(n as u64));
                if last.get().elapsed() >= Duration::from_millis(80) {
                    emit(done.get());
                }
            }
        });
        let mut source = ZipArchive::new(tracked)?;
        let mut writer = zip::ZipWriter::new(BufWriter::with_capacity(1024 * 1024, temporary.as_file_mut()));
        for i in 0..total {
            let input = source.by_index_raw(i)?;
            let name = input.name().to_owned();
            if signature_entry(&name) {
                continue;
            }
            *label.borrow_mut() = format!("Упаковка APK {}/{}: {name}", i + 1, total);
            emit(done.get());
            if name == "assets/res.npk" {
                let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored).with_alignment(4);
                writer.start_file(&name, options)?;
                let base = done.get();
                progress::copy(&mut npk, &mut writer, npk_size, "Запись нового res.npk в APK", &mut |_, current, _| {
                    emit(base + current);
                })?;
                done.set(base + npk_size);
            } else {
                let expected = done.get() + input.compressed_size();
                active.set(true);
                writer.raw_copy_file(input)?;
                active.set(false);
                if done.get() != expected {
                    return Err(io::Error::other("Raw ZIP copy size mismatch").into());
                }
            }
        }
        if done.get() != bytes_total {
            return Err(io::Error::other("APK copy total mismatch").into());
        }
        (*report.borrow_mut())("Запись центрального каталога APK", 0, 0);
        writer.finish()?.flush()?;
    }
    progress("Синхронизация APK с диском", 0, 0);
    temporary.as_file_mut().sync_all()?;
    progress("Повторная проверка всех английских таблиц в новом APK", 0, 0);
    let mut expected = tables;
    expected.extend(changed.clone());
    {
        let mut check = ZipArchive::new(BufReader::with_capacity(1024 * 1024, temporary.reopen()?))?;
        let actual = crate::nxpk::read_english_tables(&mut check, &db, progress)?;
        if actual != expected {
            return Err(io::Error::other("APK round-trip mismatch").into());
        }
    }
    let unsigned = folder.join("HPMA-Translator-unsigned.apk");
    temporary.persist_noclobber(&unsigned)?;
    let report_path = folder.join("patch_report.json");
    let mut report = serde_json::json!({
        "translated_records": count,
        "changed_dbx_files": changed.len(),
        "roundtrip_verified": true,
        "apk_signed": false,
        "requires_android_alignment_and_signing": true
    });
    fs::write(&report_path, serde_json::to_vec_pretty(&report)?)?;
    drop(npk);
    let output = folder.join("HPMA-Translator-signed.apk");
    let signed = (|| -> Result<serde_json::Value> {
        let signature = crate::signing::sign(&unsigned, &output, progress)?;
        let mut check = archive(&output)?;
        let actual = crate::nxpk::read_english_tables(&mut check, &db, progress)?;
        if actual != expected {
            return Err(io::Error::other("Signed APK resource round-trip mismatch").into());
        }
        Ok(signature)
    })();
    match signed {
        Ok(signature) => {
            report["apk_signed"] = serde_json::json!(true);
            report["requires_android_alignment_and_signing"] = serde_json::json!(false);
            report["signed_resources_verified"] = serde_json::json!(true);
            report["signature"] = signature;
            fs::write(&report_path, serde_json::to_vec_pretty(&report)?)?;
            let _ = fs::remove_file(&unsigned);
            Ok(format!("Переведено записей: {count}. APK подписан и проверен. Папка: {}", folder.display()))
        }
        Err(error) => {
            let _ = fs::remove_file(&output);
            report["signing_error"] = serde_json::json!(error.to_string());
            fs::write(&report_path, serde_json::to_vec_pretty(&report)?)?;
            Err(io::Error::other(format!("Подписание не завершено: {error}. Неподписанный APK сохранён: {}", unsigned.display())).into())
        }
    }
}

pub fn sign_existing(path: &Path, parent: &Path, progress: &mut Reporter<'_>) -> Result<String> {
    let folder = unique_named_folder(parent, "hpma_signed")?;
    let output = folder.join("HPMA-Translator-signed.apk");
    let report = crate::signing::sign(path, &output, progress)?;
    fs::write(folder.join("signing_report.json"), serde_json::to_vec_pretty(&report)?)?;
    Ok(format!("APK подписан и проверен. Папка: {}", folder.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn russian_alphabet_has_66_letters() {
        assert_eq!(RUSSIAN.chars().count(), 66);
    }

    #[test]
    fn ccz_roundtrip() {
        use std::io::Write;
        let plain = b"language_en";
        let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(plain).unwrap();
        let mut data = b"CCZ!\0\0\0\x02\0\0\0\0".to_vec();
        data.extend_from_slice(&(plain.len() as u32).to_be_bytes());
        data.extend(encoder.finish().unwrap());
        assert_eq!(unpack_ccz(&data).unwrap(), plain);
        assert!(unpack_ccz(b"bad").is_err());
    }
}
