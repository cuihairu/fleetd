//! Cursor-based reading for the dashboard's transcript subscription.
use std::fs::File;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};

const TAIL_LINES: usize = 200;
const TAIL_BYTES: u64 = 256 * 1024;
const ANCHOR_BYTES: usize = 64;

/// Offset after the last complete line, scoped to the file and its last bytes.
#[derive(Clone, Copy)]
pub(crate) struct Cursor {
    file: u64,
    offset: u64,
    anchor_len: usize,
    anchor: u64,
}

impl Cursor {
    pub(crate) fn parse(value: &str) -> Option<Self> {
        let mut fields = value.split(':');
        let cursor = Self {
            file: fields.next()?.parse().ok()?,
            offset: fields.next()?.parse().ok()?,
            anchor_len: fields.next()?.parse().ok()?,
            anchor: fields.next()?.parse().ok()?,
        };
        (fields.next().is_none()
            && (1..=ANCHOR_BYTES).contains(&cursor.anchor_len)
            && cursor.offset >= cursor.anchor_len as u64)
            .then_some(cursor)
    }

    fn matches(self, file: &mut File, identity: u64, len: u64) -> io::Result<bool> {
        if self.file != identity || self.offset > len {
            return Ok(false);
        }
        let mut anchor = [0u8; ANCHOR_BYTES];
        let anchor = &mut anchor[..self.anchor_len];
        file.seek(SeekFrom::Start(self.offset - self.anchor_len as u64))?;
        file.read_exact(anchor)?;
        Ok(anchor.last() == Some(&b'\n') && fingerprint(anchor) == self.anchor)
    }
}

fn fingerprint(value: impl Hash) -> u64 {
    let mut hash = DefaultHasher::new();
    value.hash(&mut hash);
    hash.finish()
}

fn file_identity(metadata: &std::fs::Metadata) -> u64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        fingerprint((metadata.dev(), metadata.ino(), metadata.created().ok()))
    }
    #[cfg(not(unix))]
    {
        fingerprint(metadata.created().ok())
    }
}

/// Choose the initial tail and its follow position from the same file length.
fn tail_offset(file: &mut File, len: u64) -> io::Result<u64> {
    let start = len.saturating_sub(TAIL_BYTES);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.take(len - start).read_to_end(&mut bytes)?;
    let mut newlines = bytes.iter().enumerate().rev().filter(|(_, b)| **b == b'\n');
    if let Some((at, _)) = newlines.nth(TAIL_LINES) {
        return Ok(start + at as u64 + 1);
    }
    if start == 0 {
        return Ok(0);
    }
    // Avoid beginning in the middle of a line at the byte-window boundary.
    Ok(bytes
        .iter()
        .position(|&b| b == b'\n')
        .map_or(0, |at| start + at as u64 + 1))
}

pub(crate) fn write_batch(
    mut file: File,
    stream: &mut impl Write,
    cursor: &mut Option<Cursor>,
    require_resume: bool,
) -> io::Result<()> {
    let metadata = file.metadata()?;
    let len = metadata.len();
    let identity = file_identity(&metadata);
    let mut offset = match *cursor {
        Some(current) if current.matches(&mut file, identity, len)? => current.offset,
        _ => {
            if cursor.is_some() || require_resume {
                write!(
                    stream,
                    "event: gap\nid:\ndata: Transcript gap. Showing the available tail.\n\n"
                )?;
            }
            *cursor = None;
            tail_offset(&mut file, len)?
        }
    };
    file.seek(SeekFrom::Start(offset))?;
    let mut reader = BufReader::new(file.take(len - offset));
    let mut line = Vec::new();
    while reader.read_until(b'\n', &mut line)? > 0 {
        if line.last() != Some(&b'\n') {
            break;
        }
        offset += line.len() as u64;
        let anchor_len = line.len().min(ANCHOR_BYTES);
        let anchor = fingerprint(&line[line.len() - anchor_len..]);
        let text = String::from_utf8_lossy(&line[..line.len() - 1]);
        let text = text.trim_end_matches('\r').replace('\r', " ");
        write!(
            stream,
            "id: {identity}:{offset}:{anchor_len}:{anchor}\ndata: {text}\n\n"
        )?;
        *cursor = Some(Cursor {
            file: identity,
            offset,
            anchor_len,
            anchor,
        });
        line.clear();
    }
    stream.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::OpenOptions;
    use std::path::PathBuf;

    struct Fixture(PathBuf);

    impl Fixture {
        fn new(name: &str, text: &str) -> Self {
            let path = std::env::temp_dir()
                .join(format!("fleetd-transcript-{}-{name}", std::process::id()));
            std::fs::write(&path, text).unwrap();
            Self(path)
        }

        fn file(&self) -> File {
            File::open(&self.0).unwrap()
        }

        fn append(&self, text: &str) {
            OpenOptions::new()
                .append(true)
                .open(&self.0)
                .unwrap()
                .write_all(text.as_bytes())
                .unwrap();
        }

        fn batch(&self, cursor: &mut Option<Cursor>, resume: bool) -> String {
            let mut output = Vec::new();
            write_batch(self.file(), &mut output, cursor, resume).unwrap();
            String::from_utf8(output).unwrap()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[test]
    fn append_during_tail_replay_is_resumed_without_duplicates() {
        struct AppendDuringWrite<'a> {
            file: &'a Fixture,
            output: Vec<u8>,
        }

        impl Write for AppendDuringWrite<'_> {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                if self.output.is_empty() {
                    self.file.append(" line\n");
                }
                self.output.write(data)
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let fixture = Fixture::new("append", "first\npartial");
        let mut output = AppendDuringWrite {
            file: &fixture,
            output: Vec::new(),
        };
        write_batch(fixture.file(), &mut output, &mut None, false).unwrap();
        let replay = String::from_utf8(output.output).unwrap();
        assert!(replay.contains("data: first\n"));
        assert!(!replay.contains("partial"));

        let id = replay
            .lines()
            .find_map(|line| line.strip_prefix("id: "))
            .unwrap();
        let mut cursor = Cursor::parse(id);
        let resumed = fixture.batch(&mut cursor, true);
        assert!(resumed.contains("data: partial line\n"));
        assert!(!resumed.contains("first"));
        assert!(fixture.batch(&mut cursor, true).is_empty());
    }

    #[test]
    fn rewritten_or_invalid_cursor_reports_gap() {
        let fixture = Fixture::new("rewrite", "before\n");
        let mut cursor = None;
        fixture.batch(&mut cursor, false);
        std::fs::write(&fixture.0, "rewrite\nnext\n").unwrap();
        let replay = fixture.batch(&mut cursor, true);
        assert!(replay.contains("event: gap"));
        assert!(replay.contains("data: next\n"));
        assert!(Cursor::parse("1:2:90:0").is_none());
        assert!(fixture.batch(&mut None, true).contains("event: gap"));
    }
}
