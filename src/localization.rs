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
    fn rejects_out_of_bounds_record() {
        assert!(decode_record(b"12345", 3, 9).is_err());
    }
}
