use crate::progress::Reporter;
use rmpv::Value;
use serde_json::{json, Value as Json};
use std::{collections::BTreeMap, error::Error, fs::File, io::{self, Cursor, BufWriter, Write}, path::Path};

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;
const GROUPS: [&str; 3] = ["language_name_text_os_en", "language_text_old_os_en", "language_text_os_en"];

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn msgpack(bytes: &[u8]) -> Result<Value> {
    let mut cursor = Cursor::new(bytes);
    let value = rmpv::decode::read_value(&mut cursor)?;
    if cursor.position() != bytes.len() as u64 {
        return Err(invalid("Trailing bytes in MessagePack value").into());
    }
    Ok(value)
}

fn number(value: &Value) -> Result<usize> {
    let n = value.as_u64().ok_or_else(|| invalid("Expected unsigned DBX index number"))?;
    Ok(usize::try_from(n)?)
}

fn decode_record(shard: &[u8], offset: usize, length: usize) -> Result<Json> {
    let end = offset.checked_add(length).ok_or_else(|| invalid("DBX record overflow"))?;
    let record = shard.get(offset..end).ok_or_else(|| invalid("DBX record outside shard"))?;
    if record.len() < 5 {
        return Err(invalid("Short DBX record").into());
    }
    let size = u32::from_le_bytes(record[..4].try_into()?) as usize;
    if size == 0 || size > 8 * 1024 * 1024 {
        return Err(invalid("Unsupported DBX record size").into());
    }
    let plain = lz4_flex::block::decompress(&record[4..], size)?;
    if plain.len() != size {
        return Err(invalid("LZ4 length mismatch").into());
    }
    let value = msgpack(&plain)?;
    let fields = value.as_map().ok_or_else(|| invalid("DBX record is not a map"))?;
    let mut original = serde_json::Map::new();
    for (k, v) in fields {
        let key = k.as_str().ok_or_else(|| invalid("Non-string field name"))?;
        let text = v.as_str().ok_or_else(|| invalid("Unexpected DBX field type"))?;
        if original.insert(key.to_owned(), json!(text)).is_some() {
            return Err(invalid("Duplicate DBX field").into());
        }
    }
    let english = original.remove("text_en").ok_or_else(|| invalid("Missing text_en field"))?;
    Ok(json!({"text_en": english, "text_ru": "", "metadata": original}))
}

fn decode_group(tables: &BTreeMap<String, Vec<u8>>, group: &str, progress: &mut Reporter<'_>) -> Result<BTreeMap<String, Json>> {
    let stem = format!("dbx_new\\{group}");
    let header = tables.get(&format!("{stem}.dbxhz")).ok_or_else(|| invalid(format!("Missing header for {group}")))?;
    let value = msgpack(header)?;
    let entries = value.as_map().ok_or_else(|| invalid("DBXHZ is not a map"))?;
    let mut result = BTreeMap::new();
    let label = format!("Декодирование записей: {group}");
    for (i, (key, value)) in entries.iter().enumerate() {
        if i % 128 == 0 {
            progress(&label, i as u64, entries.len() as u64);
        }
        let key = key.as_str().ok_or_else(|| invalid("Non-string localization key"))?;
        let record = value.as_array().ok_or_else(|| invalid("DBXHZ record is not an array"))?;
        if !(2..=3).contains(&record.len()) {
            return Err(invalid("Unexpected DBXHZ record length").into());
        }
        let offset = number(&record[0])?;
        let length = number(&record[1])?;
        let shard_id = if record.len() == 3 { number(&record[2])? } else { 0 };
        let shard_name = if shard_id == 0 { format!("{stem}.dbxz") } else { format!("{stem}_{shard_id}.dbxz") };
        let shard = tables.get(&shard_name).ok_or_else(|| invalid(format!("Missing shard: {shard_name}")))?;
        let decoded = decode_record(shard, offset, length).map_err(|e| invalid(format!("{group}/{key}: {e}")))?;
        if result.insert(key.to_owned(), decoded).is_some() {
            return Err(invalid(format!("Duplicate localization key: {key}")).into());
        }
    }
    progress(&label, entries.len() as u64, entries.len() as u64);
    Ok(result)
}

pub fn export(tables: &BTreeMap<String, Vec<u8>>, folder: &Path, progress: &mut Reporter<'_>) -> Result<usize> {
    let mut groups = Vec::new();
    for group in GROUPS {
        groups.push((group, decode_group(tables, group, progress)?));
    }
    let mut counts = BTreeMap::new();
    let mut total = 0usize;
    for (i, (group, records)) in groups.iter().enumerate() {
        progress(&format!("Сохранение JSON: {group}"), i as u64, groups.len() as u64);
        let mut writer = BufWriter::new(File::create(folder.join(format!("{group}.json")))?);
        serde_json::to_writer_pretty(&mut writer, records)?;
        writer.write_all(b"\n")?;
        writer.flush()?;
        counts.insert(*group, records.len());
        total += records.len();
    }
    let mut report = BufWriter::new(File::create(folder.join("export_report.json"))?);
    serde_json::to_writer_pretty(&mut report, &json!({"source_tables": tables.len(), "total_records": total, "groups": counts}))?;
    report.write_all(b"\n")?;
    report.flush()?;
    progress("Экспорт завершён", groups.len() as u64, groups.len() as u64);
    Ok(total)
}

fn encoded(value: &Value) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    rmpv::encode::write_value(&mut bytes, value)?;
    Ok(bytes)
}

fn format_tokens(s: &str) -> BTreeMap<String, usize> {
    use std::sync::OnceLock;
    static TOKENS: OnceLock<regex::Regex> = OnceLock::new();
    let re = TOKENS.get_or_init(|| regex::Regex::new(r"(?s)<[^<>\r\n]+>|\{[^{}\r\n]+\}|%(?:\([^)]+\))?(?:\d+\$)?[-+#0-9.*]*[a-zA-Z%]|#[0-9a-fA-F]{6,8}\b|\\[nrt]").unwrap());
    let mut out = BTreeMap::new();
    for token in re.find_iter(s) {
        *out.entry(token.as_str().to_owned()).or_default() += 1;
    }
    out
}

pub fn import(
    tables: &BTreeMap<String, Vec<u8>>,
    folder: &Path,
    progress: &mut Reporter<'_>,
) -> Result<(BTreeMap<String, Vec<u8>>, usize)> {
    let mut changed = BTreeMap::new();
    let mut total = 0;
    for group in GROUPS {
        let file = folder.join(format!("{group}.json"));
        if !file.is_file() {
            continue;
        }
        progress(&format!("Проверка JSON: {group}"), 0, 0);
        if file.metadata()?.len() > 128 * 1024 * 1024 {
            return Err(invalid("Translation JSON exceeds size limit").into());
        }
        let imported: BTreeMap<String, Json> = serde_json::from_reader(std::io::BufReader::new(File::open(file)?))?;
        let original = decode_group(tables, group, progress)?;
        let mut translations = BTreeMap::new();
        for (key, entry) in imported {
            let ru = entry.get("text_ru").and_then(Json::as_str).ok_or_else(|| invalid(format!("{group}/{key}: text_ru must be a string")))?;
            let old = original.get(&key).ok_or_else(|| invalid(format!("{group}/{key}: unknown key")))?;
            if entry.get("text_en") != old.get("text_en") || entry.get("metadata") != old.get("metadata") {
                return Err(invalid(format!("{group}/{key}: original text or metadata changed")).into());
            }
            let en = old["text_en"].as_str().ok_or_else(|| invalid("Invalid original text"))?;
            if ru.trim().is_empty() || ru == en {
                continue;
            }
            if ru.len() > 1024 * 1024 || format_tokens(en) != format_tokens(ru) {
                return Err(invalid(format!("{group}/{key}: formatting tokens differ or translation too large")).into());
            }
            translations.insert(key, ru.to_owned());
        }
        if translations.is_empty() {
            continue;
        }
        let stem = format!("dbx_new\\{group}");
        let header_name = format!("{stem}.dbxhz");
        let mut header = msgpack(&tables[&header_name])?;
        let entries = match &mut header {
            Value::Map(entries) => entries,
            _ => return Err(invalid("Invalid header").into()),
        };
        let mut shards = BTreeMap::<usize, Vec<(usize, usize, usize)>>::new();
        for (i, (_, row)) in entries.iter().enumerate() {
            let row = row.as_array().ok_or_else(|| invalid("Invalid index row"))?;
            let shard_id = if row.len() == 3 { number(&row[2])? } else { 0 };
            shards.entry(shard_id).or_default().push((number(&row[0])?, number(&row[1])?, i));
        }
        for (shard_id, mut records) in shards {
            if !records.iter().any(|(_, _, i)| entries[*i].0.as_str().is_some_and(|key| translations.contains_key(key))) {
                continue;
            }
            records.sort_by_key(|record| record.0);
            let shard_name = if shard_id == 0 { format!("{stem}.dbxz") } else { format!("{stem}_{shard_id}.dbxz") };
            let source = &tables[&shard_name];
            let mut output = Vec::with_capacity(source.len());
            let mut cursor = 0usize;
            for (i, (offset, length, row_index)) in records.iter().copied().enumerate() {
                if i % 128 == 0 {
                    progress(&format!("Пересборка {group}, блок {shard_id}"), i as u64, records.len() as u64);
                }
                if offset != cursor {
                    return Err(invalid("Non-contiguous DBX records").into());
                }
                let end = offset.checked_add(length).ok_or_else(|| invalid("DBX range overflow"))?;
                let bytes = source.get(offset..end).ok_or_else(|| invalid("Invalid DBX range"))?;
                let new_offset = output.len();
                let (key, row) = &mut entries[row_index];
                let key = key.as_str().ok_or_else(|| invalid("Invalid DBX key"))?;
                if let Some(ru) = translations.get(key) {
                    let size = u32::from_le_bytes(bytes[..4].try_into()?) as usize;
                    let plain = lz4_flex::block::decompress(&bytes[4..], size)?;
                    let mut value = msgpack(&plain)?;
                    let fields = match &mut value {
                        Value::Map(fields) => fields,
                        _ => return Err(invalid("Invalid DBX record").into()),
                    };
                    let (_, field) = fields.iter_mut().find(|(key, _)| key.as_str() == Some("text_en")).ok_or_else(|| invalid("Missing text_en"))?;
                    *field = Value::from(ru.as_str());
                    output.extend(lz4_flex::block::compress_prepend_size(&encoded(&value)?));
                } else {
                    output.extend_from_slice(bytes);
                }
                let row = match row {
                    Value::Array(row) => row,
                    _ => return Err(invalid("Invalid index row").into()),
                };
                row[0] = Value::from(new_offset as u64);
                row[1] = Value::from((output.len() - new_offset) as u64);
                cursor = end;
            }
            if cursor != source.len() {
                return Err(invalid("Unexpected trailing DBX shard data").into());
            }
            changed.insert(shard_name, output);
        }
        changed.insert(header_name, encoded(&header)?);
        let mut check = tables.clone();
        check.extend(changed.clone());
        let decoded = decode_group(&check, group, progress)?;
        if decoded.len() != original.len() {
            return Err(invalid("Round-trip count mismatch").into());
        }
        for (key, old) in original {
            let new = decoded.get(&key).ok_or_else(|| invalid("Round-trip missing key"))?;
            let expected = translations.get(&key).map(String::as_str).or_else(|| old["text_en"].as_str());
            if new["text_en"].as_str() != expected || new["metadata"] != old["metadata"] {
                return Err(invalid(format!("Round-trip mismatch: {group}/{key}")).into());
            }
        }
        total += translations.len();
    }
    if total == 0 {
        return Err(invalid("Нет заполненных полей text_ru").into());
    }
    Ok((changed, total))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packed(value: &Value) -> Vec<u8> {
        let mut data = Vec::new();
        rmpv::encode::write_value(&mut data, value).unwrap();
        data
    }

    #[test]
    fn decode_group_with_default_and_numbered_shards() {
        let value = Value::Map(vec![(Value::from("text_en"), Value::from("Hello {0}")), (Value::from("is_translate"), Value::from("1"))]);
        let record = lz4_flex::block::compress_prepend_size(&packed(&value));
        let len = record.len() as u64;
        let header = Value::Map(vec![
            (Value::from("key_a"), Value::Array(vec![Value::from(0u64), Value::from(len)])),
            (Value::from("key_b"), Value::Array(vec![Value::from(0u64), Value::from(len), Value::from(1u64)])),
        ]);
        let stem = "dbx_new\\language_text_os_en";
        let tables = BTreeMap::from([
            (format!("{stem}.dbxhz"), packed(&header)),
            (format!("{stem}.dbxz"), record.clone()),
            (format!("{stem}_1.dbxz"), record),
        ]);
        let result = decode_group(&tables, "language_text_os_en", &mut |_, _, _| {}).unwrap();
        assert_eq!(result.len(), 2);
        assert_eq!(result["key_a"]["text_en"], "Hello {0}");
        assert_eq!(result["key_b"]["metadata"]["is_translate"], "1");
        assert_eq!(result["key_b"]["text_ru"], "");
    }

    #[test]
    fn validates_tokens() {
        assert_eq!(format_tokens("<color=x>Hello {0}</color> %s"), format_tokens("<color=x>Привет {0}</color> %s"));
        assert_ne!(format_tokens("Hello {0}"), format_tokens("Привет {1}"));
    }

    #[test]
    fn imports_sparse_translation_and_preserves_other_record() {
        let first = Value::Map(vec![(Value::from("text_en"), Value::from("Hello {0}"))]);
        let second = Value::Map(vec![(Value::from("text_en"), Value::from("Untouched"))]);
        let mut shard = lz4_flex::block::compress_prepend_size(&packed(&first));
        let offset = shard.len();
        let tail = lz4_flex::block::compress_prepend_size(&packed(&second));
        shard.extend(&tail);
        let header = Value::Map(vec![
            (Value::from("key_a"), Value::Array(vec![Value::from(0u64), Value::from(offset as u64)])),
            (Value::from("key_b"), Value::Array(vec![Value::from(offset as u64), Value::from(tail.len() as u64)])),
        ]);
        let stem = "dbx_new\\language_text_os_en";
        let mut tables = BTreeMap::from([
            (format!("{stem}.dbxhz"), packed(&header)),
            (format!("{stem}.dbxz"), shard),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let input = json!({"key_a": {"text_en": "Hello {0}", "text_ru": "Привет {0}", "metadata": {}}});
        std::fs::write(dir.path().join("language_text_os_en.json"), serde_json::to_vec(&input).unwrap()).unwrap();
        let (modified, count) = import(&tables, dir.path(), &mut |_, _, _| {}).unwrap();
        assert_eq!(count, 1);
        tables.extend(modified);
        let result = decode_group(&tables, "language_text_os_en", &mut |_, _, _| {}).unwrap();
        assert_eq!(result["key_a"]["text_en"], "Привет {0}");
        assert_eq!(result["key_b"]["text_en"], "Untouched");
        assert!(tables[&format!("{stem}.dbxz")].ends_with(&tail));
    }

    #[test]
    fn rejects_out_of_bounds_record() {
        assert!(decode_record(b"12345", 3, 9).is_err());
    }
}
