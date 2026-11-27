use std::{io::{self, Read, Write}, time::{Duration, Instant}};

#[derive(Clone, Default)]
pub struct State {
    pub operation: String,
    pub done: u64,
    pub total: u64,
}

pub type Reporter<'a> = dyn FnMut(&str, u64, u64) + 'a;

pub fn copy(
    reader: &mut impl Read,
    writer: &mut impl Write,
    total: u64,
    label: &str,
    progress: &mut Reporter<'_>,
) -> io::Result<()> {
    let mut buffer = vec![0u8; 256 * 1024];
    let mut done = 0u64;
    let mut last = Instant::now();
    progress(label, 0, total);
    while done < total {
        let limit = (total - done).min(buffer.len() as u64) as usize;
        let count = match reader.read(&mut buffer[..limit]) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if count == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "Truncated resource"));
        }
        writer.write_all(&buffer[..count])?;
        done += count as u64;
        if last.elapsed() >= Duration::from_millis(80) || done == total {
            progress(label, done, total);
            last = Instant::now();
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_actual_bytes() {
        let input = vec![7u8; 300_000];
        let mut output = Vec::new();
        let mut events = Vec::new();
        copy(&mut input.as_slice(), &mut output, input.len() as u64, "test", &mut |_, done, total| events.push((done, total))).unwrap();
        assert_eq!(input, output);
        assert_eq!(events.first(), Some(&(0, 300_000)));
        assert_eq!(events.last(), Some(&(300_000, 300_000)));
        assert!(events.windows(2).all(|p| p[0].0 <= p[1].0));
    }

    #[test]
    fn rejects_short_input() {
        assert!(copy(&mut &b"abc"[..], &mut io::sink(), 4, "test", &mut |_, _, _| {}).is_err());
    }
}
