//! The scan of a window's records file that decodes only the records it selects
//! ([`Window::visit_selected`]).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Read as _, Seek as _, SeekFrom};
use std::path::Path;

use anyhow::{Context as _, Result};
use serde::Deserialize;

#[cfg(test)]
use super::read_probe;
use super::{SourcedRecord, Window, MAX_LINE_BYTES, STREAM_RECORD_BUFFER_BYTES};

#[cfg(test)]
thread_local! {
    /// A buffer size for the scans a test runs on its own thread, in place of
    /// [`MAX_LINE_BYTES`], so a line over it need not be 8 MiB.
    static MAX_LINE_BYTES_IN_TEST: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
}

/// The most bytes a scan's buffer holds: [`MAX_LINE_BYTES`], or a test's own.
fn max_line_bytes() -> usize {
    #[cfg(test)]
    if let Some(bytes) = MAX_LINE_BYTES_IN_TEST.with(std::cell::Cell::get) {
        return bytes;
    }
    MAX_LINE_BYTES
}

impl Window {
    /// Visits the records of this window whose pointers are in `wanted`, in the order the
    /// window holds them, each with its index among the window's records of the same source.
    /// Sorted by source and index, the visited records fall in the order
    /// [`Window::records_by_source`] holds them.
    ///
    /// The scan reads the records file once, a line at a time. It parses the header of each
    /// line, its source and pointer, and decodes the whole record only of a line whose pointer
    /// is wanted, from the same slice of the line. It reads the file
    /// [`STREAM_RECORD_BUFFER_BYTES`] at a time into one buffer that grows to hold a line
    /// whole, up to [`MAX_LINE_BYTES`]. A line that buffer cannot hold with its newline is read
    /// whole into a buffer of its own size, once the scan has let go of its own. So the scan
    /// holds at most [`MAX_LINE_BYTES`] of the file, or one longer line and nothing else.
    ///
    /// # Errors
    ///
    /// Returns an error when the file cannot be read, a line is not UTF-8, a header or a
    /// wanted record cannot be decoded, or the visitor returns an error. The visitor may have
    /// been given records of earlier lines by then. Fields outside the header of records not
    /// wanted are checked as JSON, but not validated against the full record schema.
    pub(crate) fn visit_selected(
        &self,
        wanted: &BTreeSet<&str>,
        mut visit: impl FnMut(usize, SourcedRecord) -> Result<()>,
    ) -> Result<()> {
        let path = self.dir.join("records.jsonl");
        #[cfg(test)]
        let _reading = read_probe::Reading::begin(&self.dir, read_probe::RECORDS);
        let mut lines = RecordLines::open(&path)?;
        // How many lines of each source the scan has read.
        let mut read: BTreeMap<String, usize> = BTreeMap::new();
        let mut number = 0;
        loop {
            number += 1;
            let Some(selected) = lines.parse_line(number, |line| {
                let header: RecordHeader = serde_json::from_str(line)?;
                let count = read.entry(header.source).or_default();
                let index = *count;
                *count += 1;
                if !wanted.contains(header.record.pointer.as_str()) {
                    return Ok(None);
                }
                serde_json::from_str::<SourcedRecord>(line).map(|record| Some((index, record)))
            })?
            else {
                return Ok(());
            };
            if let Some((index, record)) = selected {
                visit(index, record)?;
            }
        }
    }
}

#[derive(Deserialize)]
struct RecordHeader {
    source: String,
    record: PointerHeader,
}

struct PointerHeader {
    pointer: String,
}

impl<'de> Deserialize<'de> for PointerHeader {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(field_identifier, rename_all = "snake_case")]
        enum Field {
            Pointer,
            #[serde(other)]
            Other,
        }

        struct PointerVisitor;

        impl<'de> serde::de::Visitor<'de> for PointerVisitor {
            type Value = PointerHeader;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a record with a pointer")
            }

            fn visit_map<M: serde::de::MapAccess<'de>>(
                self,
                mut map: M,
            ) -> Result<Self::Value, M::Error> {
                let mut pointer = None;
                while let Some(field) = map.next_key()? {
                    match field {
                        Field::Pointer => {
                            if pointer.is_some() {
                                return Err(serde::de::Error::duplicate_field("pointer"));
                            }
                            pointer = Some(map.next_value()?);
                        }
                        Field::Other => {
                            map.next_value::<serde::de::IgnoredAny>()?;
                        }
                    }
                }
                Ok(PointerHeader {
                    pointer: pointer.ok_or_else(|| serde::de::Error::missing_field("pointer"))?,
                })
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                let pointer = seq
                    .next_element()?
                    .ok_or_else(|| serde::de::Error::invalid_length(0, &self))?;
                while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                Ok(PointerHeader { pointer })
            }
        }

        deserializer.deserialize_struct("Record", &["pointer"], PointerVisitor)
    }
}

/// Where the line a [`RecordLines`] is at ends ([`RecordLines::line_end`]).
enum LineEnd {
    /// The buffer holds the whole line as its first `length` unread bytes, followed by a
    /// newline when `newline` says so.
    Held { length: usize, newline: bool },
    /// The line, `length` bytes from `start` in the file, is longer than the buffer holds with
    /// its newline, and the buffer holds none of it. `newline` says whether one follows it.
    Beyond {
        start: usize,
        length: usize,
        newline: bool,
    },
}

/// A records file read a line at a time into one buffer, which is all of the file the reader
/// holds. It reads [`STREAM_RECORD_BUFFER_BYTES`] at a time, and the buffer grows to hold a
/// whole line, up to [`MAX_LINE_BYTES`]; a line is parsed from it as one slice. A line the
/// buffer cannot hold with its newline is read whole into a buffer of its own size instead
/// ([`RecordLines::oversized`]).
struct RecordLines<'a> {
    path: &'a Path,
    file: fs::File,
    /// The bytes read from the file from `base` on, up to where the file is read to.
    buffer: Vec<u8>,
    /// The most bytes `buffer` holds: [`MAX_LINE_BYTES`], or a test's own.
    max: usize,
    /// The offset in the file of the buffer's first byte.
    base: usize,
    /// The first byte of the buffer that no line has read yet.
    start: usize,
}

impl<'a> RecordLines<'a> {
    fn open(path: &'a Path) -> Result<Self> {
        let file = fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
        Ok(Self {
            path,
            file,
            buffer: Vec::new(),
            max: max_line_bytes(),
            base: 0,
            start: 0,
        })
    }

    /// The bytes read into the buffer that no line has read yet.
    fn unread(&self) -> &[u8] {
        self.buffer.get(self.start..).unwrap_or_default()
    }

    /// Moves the unread bytes to the front of the buffer and reads up to
    /// [`STREAM_RECORD_BUFFER_BYTES`] of the file after them, growing the buffer to at most
    /// `max` bytes, and returns how many bytes it read: none at the end of the file, or when
    /// the unread bytes fill `max`.
    fn fill(&mut self) -> io::Result<usize> {
        if self.start > 0 {
            self.buffer.drain(..self.start);
            self.base += self.start;
            self.start = 0;
        }
        let held = self.buffer.len();
        let wanted = held + STREAM_RECORD_BUFFER_BYTES.min(self.max.saturating_sub(held));
        if wanted == held {
            return Ok(0);
        }
        if self.buffer.capacity() < wanted {
            // Doubled, as a vector grows, but never past `max`.
            let capacity = self
                .buffer
                .capacity()
                .saturating_mul(2)
                .clamp(wanted, self.max.max(wanted));
            self.buffer.reserve_exact(capacity - held);
        }
        self.buffer.resize(wanted, 0);
        let read = loop {
            match self
                .file
                .read(self.buffer.get_mut(held..).unwrap_or_default())
            {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                read => break read,
            }
        };
        self.buffer
            .truncate(held + read.as_ref().copied().unwrap_or(0));
        read
    }

    /// Whether the file has no byte left to read.
    fn at_end(&mut self) -> io::Result<bool> {
        Ok(self.start == self.buffer.len() && self.fill()? == 0)
    }

    /// Finds where the next line ends: reads on until the unread bytes hold a newline or the
    /// file ends. Once the line fills the buffer with no newline in it, the buffer lets go of
    /// the part of the line it holds and reads on a read at a time, holding only that read, to
    /// find where the line ends.
    fn line_end(&mut self) -> io::Result<LineEnd> {
        // Where the line starts in the file.
        let start = self.base + self.start;
        // Whether the buffer let go of the part of the line it held.
        let mut beyond = false;
        // How many unread bytes are known to hold no newline.
        let mut searched = 0;
        let (length, newline) = loop {
            let unread = self.unread();
            if let Some(at) = unread.get(searched..).and_then(find_newline) {
                break (searched + at, true);
            }
            searched = unread.len();
            if beyond || (self.start == 0 && searched >= self.max) {
                beyond = true;
                self.base += self.buffer.len();
                self.buffer.clear();
                searched = 0;
            }
            if self.fill()? == 0 {
                // The file's last line, with no newline after it.
                break (self.unread().len(), false);
            }
        };
        Ok(if beyond {
            // The line ends `length` bytes into the buffer, whose first byte is at `base`.
            LineEnd::Beyond {
                start,
                length: self.base + length - start,
                newline,
            }
        } else {
            LineEnd::Held { length, newline }
        })
    }

    /// Reads the next line and parses it with `parse` from one slice of the whole line, naming
    /// it line `number` in an error, or returns `None` at the end of the file. The line is
    /// checked as UTF-8 before `parse` reads it, as [`parse_records`](super::parse_records)
    /// checks it.
    fn parse_line<T>(
        &mut self,
        number: usize,
        parse: impl FnOnce(&str) -> serde_json::Result<T>,
    ) -> Result<Option<T>> {
        let path = self.path;
        let reading = || format!("reading {} line {number}", path.display());
        if self.at_end().with_context(reading)? {
            return Ok(None);
        }
        match self.line_end().with_context(reading)? {
            LineEnd::Held { length, newline } => {
                let line = self.unread().get(..length).unwrap_or_default();
                let parsed = decode_line(line, path, number, parse);
                self.start += length + usize::from(newline);
                parsed.map(Some)
            }
            LineEnd::Beyond {
                start,
                length,
                newline,
            } => {
                #[cfg(test)]
                if let Some(dir) = path.parent() {
                    read_probe::alone(dir);
                }
                let line = self
                    .oversized(start, length, newline)
                    .with_context(reading)?;
                decode_line(&line, path, number, parse).map(Some)
            }
        }
    }

    /// Reads the line of `length` bytes at `start` in the file, which the buffer cannot hold
    /// with its newline, whole into a buffer of its own size, with the newline after it when
    /// `newline` says one follows. The reader lets go of its own buffer first, so while it
    /// holds the line it holds nothing else, and then reads on from the line after it.
    fn oversized(&mut self, start: usize, length: usize, newline: bool) -> io::Result<Vec<u8>> {
        self.buffer = Vec::new();
        let position = u64::try_from(start).map_err(io::Error::other)?;
        self.file.seek(SeekFrom::Start(position))?;
        let mut line = vec![0; length + usize::from(newline)];
        self.file.read_exact(&mut line)?;
        line.truncate(length);
        self.base = start + length + usize::from(newline);
        self.start = 0;
        Ok(line)
    }
}

/// Parses `line`, one whole line of the records file at `path`, with `parse`, naming it line
/// `number` in an error. The line is checked as UTF-8 first, as `lines()` checks it.
fn decode_line<T>(
    line: &[u8],
    path: &Path,
    number: usize,
    parse: impl FnOnce(&str) -> serde_json::Result<T>,
) -> Result<T> {
    #[cfg(test)]
    if let Some(dir) = path.parent() {
        read_probe::slice(dir, line.len());
    }
    let line = std::str::from_utf8(line)
        .map_err(|_| invalid_utf8())
        .with_context(|| format!("reading {} line {number}", path.display()))?;
    parse(line).with_context(|| format!("decoding {} line {number}", path.display()))
}

/// The error `lines()` gives a line that is not UTF-8.
fn invalid_utf8() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "stream did not contain valid UTF-8",
    )
}

/// The index of the first newline in `bytes`, looked for eight bytes at a time.
fn find_newline(bytes: &[u8]) -> Option<usize> {
    const ONES: u64 = u64::from_ne_bytes([0x01; 8]);
    const HIGH_BITS: u64 = u64::from_ne_bytes([0x80; 8]);
    const NEWLINES: u64 = u64::from_ne_bytes([b'\n'; 8]);
    let (words, _) = bytes.as_chunks::<8>();
    // A word holds a newline when one of its bytes is zero once the newlines are xored out.
    let skipped = words
        .iter()
        .take_while(|word| {
            let xored = u64::from_ne_bytes(**word) ^ NEWLINES;
            (xored.wrapping_sub(ONES) & !xored & HIGH_BITS) == 0
        })
        .count()
        * 8;
    let (_, rest) = bytes.split_at(skipped);
    rest.iter()
        .position(|byte| *byte == b'\n')
        .map(|at| skipped + at)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use anyhow::{Context as _, Result};

    use crate::windows::read_probe;
    use crate::windows::tests::{at, sourced, write_window};
    use crate::windows::{
        SourcedRecord, Window, WindowId, MAX_LINE_BYTES, STREAM_RECORD_BUFFER_BYTES as BUFFER,
    };

    #[test]
    fn visit_selected_visits_in_file_order_with_each_index_within_its_source() -> Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "ctx-memory-windows-stream-grouped-{}",
            std::process::id()
        ));
        write_window(
            &dir,
            at(13),
            &[
                sourced("z", "z-first"),
                sourced("a", "a-first"),
                sourced("z", "z-second"),
                sourced("a", "a-second"),
            ],
        )?;
        let window = Window {
            id: WindowId::parse("20261025T120000Z-0000")?,
            dir: dir.clone(),
        };
        let mut visited = Vec::new();
        let wanted = BTreeSet::from(["a-second", "z-first", "missing"]);
        window.visit_selected(&wanted, |index, record| {
            visited.push((index, record.source, record.record.pointer));
            Ok(())
        })?;
        let grouped = window.records().map(crate::windows::by_source);
        std::fs::remove_dir_all(&dir)?;
        assert_eq!(
            visited,
            vec![
                (0, "z".to_owned(), "z-first".to_owned()),
                (1, "a".to_owned(), "a-second".to_owned()),
            ]
        );
        // Each record's source and index find it where the window's records grouped by
        // source hold it.
        let grouped = grouped?;
        for (index, source, pointer) in &visited {
            assert_eq!(
                grouped
                    .get(source)
                    .and_then(|records| records.get(*index))
                    .map(|record| record.pointer.as_str()),
                Some(pointer.as_str()),
                "{source} {index}"
            );
        }
        Ok(())
    }

    #[test]
    fn visit_selected_missing_pointer_reads_the_records_once() -> Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "ctx-memory-windows-stream-missing-{}",
            std::process::id()
        ));
        write_window(&dir, at(13), &[sourced("a", "present")])?;
        let window = Window {
            id: WindowId::parse("20261025T120000Z-0000")?,
            dir: dir.clone(),
        };
        let mut calls = 0;
        window.visit_selected(&BTreeSet::from(["missing"]), |_, _| {
            calls += 1;
            Ok(())
        })?;
        assert_eq!(calls, 0);
        assert_eq!(read_probe::reads_of(&dir, read_probe::RECORDS), 1);
        assert_eq!(read_probe::reads_of(&dir, read_probe::FULL_RECORDS), 0);
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[test]
    fn visit_selected_accepts_sequence_encoded_records() -> Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "ctx-memory-windows-stream-sequence-{}",
            std::process::id()
        ));
        write_window(&dir, at(13), &[])?;
        std::fs::write(
            dir.join("records.jsonl"),
            r#"["a",["wanted","stream","2026-10-25T11:00:00Z",null,null,null,null,null,null,"text",[],false,null]]"#,
        )?;
        let window = Window {
            id: WindowId::parse("20261025T120000Z-0000")?,
            dir: dir.clone(),
        };
        assert_eq!(window.records()?.len(), 1);
        let mut visited = Vec::new();
        window.visit_selected(&BTreeSet::from(["wanted"]), |index, record| {
            visited.push((index, record.record.text));
            Ok(())
        })?;
        assert_eq!(visited, vec![(0, "text".to_owned())]);
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[test]
    fn visit_selected_reports_blank_invalid_and_non_utf8_lines() -> Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "ctx-memory-windows-stream-invalid-{}",
            std::process::id()
        ));
        write_window(&dir, at(13), &[sourced("a", "first")])?;
        let window = Window {
            id: WindowId::parse("20261025T120000Z-0000")?,
            dir: dir.clone(),
        };
        let path = dir.join("records.jsonl");
        let valid = std::fs::read(&path)?;
        for (suffix, kind) in [
            (b"\n".as_slice(), "decoding"),
            (b"{invalid}\n".as_slice(), "decoding"),
            (b"{invalid}\xff\n".as_slice(), "reading"),
        ] {
            let mut contents = valid.clone();
            contents.extend_from_slice(suffix);
            std::fs::write(&path, contents)?;
            let error = window
                .visit_selected(&BTreeSet::new(), |_, _| Ok(()))
                .err()
                .context("invalid line was accepted")?;
            assert!(
                error
                    .to_string()
                    .contains(&format!("{kind} {} line 2", path.display())),
                "{error:#}"
            );
        }
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[test]
    fn visit_selected_accepts_a_huge_line_and_final_line_without_newline() -> Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "ctx-memory-windows-stream-huge-{}",
            std::process::id()
        ));
        let mut large = sourced("a", "large");
        large.record.text = format!("{}🦀", "x".repeat(4 * 1024 * 1024));
        write_window(&dir, at(13), &[large])?;
        let path = dir.join("records.jsonl");
        let mut bytes = std::fs::read(&path)?;
        assert_eq!(bytes.pop(), Some(b'\n'));
        std::fs::write(&path, bytes)?;
        let window = Window {
            id: WindowId::parse("20261025T120000Z-0000")?,
            dir: dir.clone(),
        };
        let mut visited = 0;
        window.visit_selected(&BTreeSet::from(["large"]), |index, record| {
            assert_eq!(index, 0);
            assert_eq!(record.record.pointer, "large");
            assert_eq!(record.record.text.len(), 4 * 1024 * 1024 + 4);
            assert!(record.record.text.ends_with('🦀'));
            visited += 1;
            Ok(())
        })?;
        assert_eq!(visited, 1);
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[test]
    fn visit_selected_skips_giant_unselected_payload_and_keeps_indexes() -> Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "ctx-memory-windows-stream-selective-{}",
            std::process::id()
        ));
        let mut large = sourced("a", "unwanted");
        large.record.text = "x".repeat(4 * 1024 * 1024);
        large.record.raw = serde_json::json!({"payload": "y".repeat(4 * 1024 * 1024)});
        let records = [
            sourced("z", "wanted"),
            large,
            sourced("a", "other"),
            sourced("a", "wanted"),
            sourced("z", "wanted"),
        ];
        write_window(&dir, at(13), &records)?;
        let path = dir.join("records.jsonl");
        let mut lines: Vec<String> = std::fs::read_to_string(&path)?
            .lines()
            .map(str::to_owned)
            .collect();
        // Valid JSON with an invalid Record field proves the unselected record is not decoded.
        let line = lines.get_mut(1).context("missing fixture line")?;
        *line = line.replace("\"context\":false", "\"context\":\"not a boolean\"");
        std::fs::write(&path, lines.join("\n"))?;
        let window = Window {
            id: WindowId::parse("20261025T120000Z-0000")?,
            dir: dir.clone(),
        };
        let mut visited = Vec::new();
        window.visit_selected(&BTreeSet::from(["wanted"]), |index, record| {
            visited.push((index, record.source, record.record.pointer));
            Ok(())
        })?;
        assert_eq!(
            visited,
            vec![
                (0, "z".to_owned(), "wanted".to_owned()),
                (2, "a".to_owned(), "wanted".to_owned()),
                (1, "z".to_owned(), "wanted".to_owned()),
            ]
        );
        assert_eq!(read_probe::reads_of(&dir, read_probe::RECORDS), 1);
        assert_eq!(read_probe::reads_of(&dir, read_probe::FULL_RECORDS), 0);
        assert!(
            window.records().is_err(),
            "whole-record control must reject the fixture"
        );
        assert_eq!(read_probe::reads_of(&dir, read_probe::FULL_RECORDS), 1);
        assert_eq!(read_probe::reads_of(&dir, read_probe::RECORDS), 2);
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[test]
    fn visit_selected_rejects_invalid_selected_record() -> Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "ctx-memory-windows-stream-selected-invalid-{}",
            std::process::id()
        ));
        write_window(&dir, at(13), &[sourced("a", "wanted")])?;
        let path = dir.join("records.jsonl");
        let line = std::fs::read_to_string(&path)?
            .replace("\"context\":false", "\"context\":\"not a boolean\"");
        std::fs::write(&path, line)?;
        let window = Window {
            id: WindowId::parse("20261025T120000Z-0000")?,
            dir: dir.clone(),
        };
        let error = window
            .visit_selected(&BTreeSet::from(["wanted"]), |_, _| Ok(()))
            .err()
            .context("invalid selected record was accepted")?;
        assert!(error
            .to_string()
            .contains(&format!("decoding {} line 1", path.display())));
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[test]
    fn visit_selected_propagates_visitor_errors() -> Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "ctx-memory-windows-stream-visitor-error-{}",
            std::process::id()
        ));
        write_window(
            &dir,
            at(13),
            &[sourced("a", "first"), sourced("a", "second")],
        )?;
        let window = Window {
            id: WindowId::parse("20261025T120000Z-0000")?,
            dir: dir.clone(),
        };
        let mut calls = 0;
        let error = window
            .visit_selected(&BTreeSet::from(["first", "second"]), |_, _| {
                calls += 1;
                Err(anyhow::anyhow!("visitor stopped"))
            })
            .err()
            .context("visitor error was ignored")?;
        std::fs::remove_dir_all(&dir)?;
        assert_eq!(calls, 1);
        assert_eq!(error.to_string(), "visitor stopped");
        Ok(())
    }

    /// A record whose line in a records file is `bytes` long. When the line has room, a
    /// four-byte character starts two bytes before the end of the first read of the line, so a
    /// reader that reads the line a read at a time splits the character between two reads.
    fn line_of(source: &str, pointer: &str, bytes: usize) -> Result<SourcedRecord> {
        let mut record = sourced(source, pointer);
        record.record.text = "🦀".to_owned();
        let line = serde_json::to_string(&record)?;
        let crab = line.find('🦀').context("the line holds its text")?;
        let before = (BUFFER - 2)
            .checked_sub(crab)
            .filter(|before| line.len() + before <= bytes)
            .unwrap_or(0);
        let after = bytes
            .checked_sub(line.len() + before)
            .context("the line is shorter than its record")?;
        record.record.text = format!("{}🦀{}", "x".repeat(before), "x".repeat(after));
        assert_eq!(serde_json::to_string(&record)?.len(), bytes);
        Ok(record)
    }

    /// Runs `check` with the scans' own buffer size, [`MAX_LINE_BYTES`], which holds every line
    /// of these tests, and then with a buffer one byte over [`BUFFER`], which holds a line of
    /// [`BUFFER`] bytes with its newline and no longer line, so each longer line is read into a
    /// buffer of its own. `check` is given the buffer size it runs under.
    fn under_both_buffer_sizes(check: impl Fn(usize) -> Result<()>) -> Result<()> {
        check(MAX_LINE_BYTES)?;
        super::MAX_LINE_BYTES_IN_TEST.with(|max| max.set(Some(BUFFER + 1)));
        let smaller = check(BUFFER + 1);
        super::MAX_LINE_BYTES_IN_TEST.with(|max| max.set(None));
        smaller
    }

    #[test]
    fn visit_selected_decodes_selected_lines_longer_than_the_buffer() -> Result<()> {
        under_both_buffer_sizes(|max| {
            let dir = std::env::temp_dir().join(format!(
                "ctx-memory-windows-stream-long-selected-{max}-{}",
                std::process::id()
            ));
            // Lines on both sides of one read's size, and a last line longer than a read with
            // no newline after it.
            let records = [
                line_of("a", "split", 3 * BUFFER + 100)?,
                line_of("z", "short", 400)?,
                line_of("a", "fits", BUFFER - 1)?,
                line_of("a", "fills", BUFFER)?,
                line_of("a", "over", BUFFER + 1)?,
                line_of("z", "last", 2 * BUFFER + 7)?,
            ];
            write_window(&dir, at(13), &records)?;
            let path = dir.join("records.jsonl");
            let mut bytes = std::fs::read(&path)?;
            assert_eq!(bytes.pop(), Some(b'\n'));
            std::fs::write(&path, bytes)?;
            let window = Window {
                id: WindowId::parse("20261025T120000Z-0000")?,
                dir: dir.clone(),
            };
            let wanted = records
                .iter()
                .map(|record| record.record.pointer.as_str())
                .collect::<BTreeSet<_>>();
            let mut visited = Vec::new();
            window.visit_selected(&wanted, |index, record| {
                visited.push((
                    index,
                    record.source,
                    record.record.pointer,
                    record.record.text,
                ));
                Ok(())
            })?;
            // Each record in file order, with its index among the records of its source.
            let expected = [(0, 0), (0, 1), (1, 2), (2, 3), (3, 4), (1, 5)]
                .into_iter()
                .map(|(index, line)| {
                    records.get(line).map(|record| {
                        (
                            index,
                            record.source.clone(),
                            record.record.pointer.clone(),
                            record.record.text.clone(),
                        )
                    })
                })
                .collect::<Option<Vec<_>>>()
                .context("missing fixture record")?;
            assert_eq!(visited, expected);
            assert_eq!(read_probe::reads_of(&dir, read_probe::RECORDS), 1);
            assert_eq!(read_probe::reads_of(&dir, read_probe::FULL_RECORDS), 0);
            // The smaller buffer holds "fills" with its newline, to its last byte, but not
            // "split", "over" or "last", each of which the scan reads alone, once.
            assert_eq!(
                read_probe::slices(&dir).alone,
                if max == MAX_LINE_BYTES { 0 } else { 3 }
            );
            std::fs::remove_dir_all(&dir)?;
            Ok(())
        })
    }

    /// Each line a scan reads, however much longer than one read of the file it is, is parsed
    /// from one slice of the whole line, once: a selected line's record is decoded from the
    /// slice its header was parsed from.
    #[test]
    fn visit_selected_parses_each_line_from_one_slice() -> Result<()> {
        under_both_buffer_sizes(|max| {
            let dir = std::env::temp_dir().join(format!(
                "ctx-memory-windows-stream-one-slice-{max}-{}",
                std::process::id()
            ));
            let records = [
                line_of("a", "unwanted", 4 * 1024 * 1024)?,
                line_of("a", "wanted", 3 * 1024 * 1024)?,
                sourced("z", "wanted"),
                line_of("z", "last", 2 * BUFFER + 7)?,
            ];
            write_window(&dir, at(13), &records)?;
            let path = dir.join("records.jsonl");
            let mut bytes = std::fs::read(&path)?;
            assert_eq!(bytes.pop(), Some(b'\n'));
            std::fs::write(&path, bytes)?;
            let lengths = records
                .iter()
                .map(|record| Ok(serde_json::to_string(record)?.len()))
                .collect::<Result<Vec<_>>>()?;
            let window = Window {
                id: WindowId::parse("20261025T120000Z-0000")?,
                dir: dir.clone(),
            };
            let mut visited = Vec::new();
            window.visit_selected(&BTreeSet::from(["wanted", "last"]), |index, record| {
                visited.push((index, record.record.pointer));
                Ok(())
            })?;
            let slices = read_probe::slices(&dir);
            std::fs::remove_dir_all(&dir)?;
            assert_eq!(
                visited,
                vec![
                    (1, "wanted".to_owned()),
                    (0, "wanted".to_owned()),
                    (1, "last".to_owned()),
                ]
            );
            assert_eq!(
                slices,
                read_probe::Slices {
                    lines: records.len(),
                    bytes: lengths.iter().sum::<usize>(),
                    // The smaller buffer holds only the short line: the scan reads the other
                    // three alone, once each.
                    alone: if max == MAX_LINE_BYTES { 0 } else { 3 },
                },
                "a line was not parsed from one slice of it: {lengths:?}"
            );
            Ok(())
        })
    }

    #[test]
    fn visit_selected_skips_unselected_lines_longer_than_the_buffer() -> Result<()> {
        under_both_buffer_sizes(|max| {
            let dir = std::env::temp_dir().join(format!(
                "ctx-memory-windows-stream-long-unselected-{max}-{}",
                std::process::id()
            ));
            // Each unselected line grows by ten bytes below: to three reads less ten bytes,
            // and to exactly one read.
            let records = [
                line_of("a", "unwanted", 3 * BUFFER - 20)?,
                sourced("a", "wanted"),
                line_of("z", "unwanted", BUFFER - 10)?,
                sourced("z", "wanted"),
            ];
            write_window(&dir, at(13), &records)?;
            let path = dir.join("records.jsonl");
            let mut lines: Vec<String> = std::fs::read_to_string(&path)?
                .lines()
                .map(str::to_owned)
                .collect();
            // Valid JSON with an invalid Record field proves the unselected records are not
            // decoded.
            for index in [0, 2] {
                let line = lines.get_mut(index).context("missing fixture line")?;
                *line = line.replace("\"context\":false", "\"context\":\"not a boolean\"");
            }
            assert_eq!(lines.get(2).map(String::len), Some(BUFFER));
            std::fs::write(&path, lines.join("\n") + "\n")?;
            let window = Window {
                id: WindowId::parse("20261025T120000Z-0000")?,
                dir: dir.clone(),
            };
            let mut visited = Vec::new();
            window.visit_selected(&BTreeSet::from(["wanted"]), |index, record| {
                visited.push((index, record.source, record.record.pointer));
                Ok(())
            })?;
            assert_eq!(
                visited,
                vec![
                    (1, "a".to_owned(), "wanted".to_owned()),
                    (1, "z".to_owned(), "wanted".to_owned()),
                ]
            );
            assert_eq!(read_probe::reads_of(&dir, read_probe::RECORDS), 1);
            assert_eq!(read_probe::reads_of(&dir, read_probe::FULL_RECORDS), 0);
            assert!(
                window.records().is_err(),
                "whole-record control must reject the fixture"
            );
            std::fs::remove_dir_all(&dir)?;
            Ok(())
        })
    }

    #[test]
    fn visit_selected_reports_invalid_lines_longer_than_the_buffer() -> Result<()> {
        under_both_buffer_sizes(|max| {
            let dir = std::env::temp_dir().join(format!(
                "ctx-memory-windows-stream-long-invalid-{max}-{}",
                std::process::id()
            ));
            write_window(&dir, at(13), &[sourced("a", "first")])?;
            let window = Window {
                id: WindowId::parse("20261025T120000Z-0000")?,
                dir: dir.clone(),
            };
            let path = dir.join("records.jsonl");
            let valid = std::fs::read(&path)?;
            let padding = "x".repeat(3 * BUFFER);
            // A JSON error before a byte that is not UTF-8 reports the UTF-8, as a short line
            // does.
            let mut not_utf8 = format!("{{invalid}}{padding}").into_bytes();
            not_utf8.push(0xff);
            // A character the line's end cuts short.
            let mut cut = format!("{{\"other\":\"{padding}").into_bytes();
            cut.extend_from_slice(&[0xf0, 0x9f, 0xa6]);
            // A four-byte character across the end of a read, whose last two bytes are not
            // its own.
            let mut split = serde_json::to_vec(&line_of("a", "split", 3 * BUFFER)?)?;
            let crab = split
                .windows(4)
                .position(|bytes| bytes == "🦀".as_bytes())
                .context("the line holds its character")?;
            split
                .get_mut(crab + 2..crab + 4)
                .context("the character is whole")?
                .copy_from_slice(b"xx");
            let mismatched = serde_json::to_string(&line_of("a", "wanted", 3 * BUFFER)?)?
                .replace("\"context\":false", "\"context\":\"not a boolean\"");
            for (line, wanted, kind) in [
                (not_utf8, BTreeSet::new(), "reading"),
                (
                    format!("{{invalid}}{padding}").into_bytes(),
                    BTreeSet::new(),
                    "decoding",
                ),
                (cut, BTreeSet::new(), "reading"),
                (split, BTreeSet::new(), "reading"),
                (
                    mismatched.into_bytes(),
                    BTreeSet::from(["wanted"]),
                    "decoding",
                ),
            ] {
                let mut contents = valid.clone();
                contents.extend_from_slice(&line);
                contents.push(b'\n');
                std::fs::write(&path, contents)?;
                let error = window
                    .visit_selected(&wanted, |_, _| Ok(()))
                    .err()
                    .context("invalid line was accepted")?;
                assert!(
                    error
                        .to_string()
                        .contains(&format!("{kind} {} line 2", path.display())),
                    "{error:#}"
                );
            }
            std::fs::remove_dir_all(&dir)?;
            Ok(())
        })
    }
}
