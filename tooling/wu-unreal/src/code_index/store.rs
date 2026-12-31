//! The index file: symbols sorted by name, and which files mention each
//! identifier. It is mapped rather than read, so an idle index costs almost no
//! memory and opening one does not depend on its size.

use super::scanner::{FileSymbols, Symbol, SymbolKind, identifier_hash};
use anyhow::{Context as _, Result, bail};
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::hash::{BuildHasher as _, BuildHasherDefault, DefaultHasher};
use std::io::{Seek, SeekFrom, Write};
use std::path::Path;

/// Change this with the format or the scanner's rules, so old files are rebuilt.
const MAGIC: &[u8; 8] = b"WUUECI02";
const HEADER_LENGTH: usize = 8 + 8 * SECTIONS;
const SECTIONS: usize = 7;
const FILE_RECORD: usize = 24;
const NAME_RECORD: usize = 8;
const SYMBOL_RECORD: usize = 28;
const TERM_RECORD: usize = 12;
/// Postings are inverted one hash range at a time to bound memory.
const PARTITION_BITS: u32 = 5;

#[derive(Clone, Copy)]
enum Section {
    Files,
    Strings,
    Names,
    Symbols,
    Terms,
    Postings,
    End,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileStamp {
    pub path: String,
    pub size: u64,
    pub modified: u64,
}

#[derive(Default)]
struct Strings {
    blob: Vec<u8>,
    offsets: HashMap<u64, u32>,
    hasher: BuildHasherDefault<DefaultHasher>,
}

impl Strings {
    fn intern(&mut self, text: &str) -> u32 {
        let bytes = &text.as_bytes()[..text.len().min(usize::from(u16::MAX))];
        let hash = self.hasher.hash_one(bytes);
        let offset = self.blob.len() as u32;
        match self.offsets.entry(hash) {
            Entry::Occupied(entry) if string_at(&self.blob, *entry.get() as usize) == bytes => {
                return *entry.get();
            }
            // A hash collision: store the text again under its own offset.
            Entry::Occupied(_) => {}
            Entry::Vacant(entry) => {
                entry.insert(offset);
            }
        }
        self.blob
            .extend_from_slice(&(bytes.len() as u16).to_le_bytes());
        self.blob.extend_from_slice(bytes);
        offset
    }
}

fn string_at(blob: &[u8], offset: usize) -> &[u8] {
    let Some(length) = blob.get(offset..offset + 2) else {
        return &[];
    };
    let length = usize::from(u16::from_le_bytes([length[0], length[1]]));
    blob.get(offset + 2..offset + 2 + length).unwrap_or(&[])
}

struct SymbolRecord {
    name: u32,
    container: u32,
    type_name: u32,
    file: u32,
    line: u32,
    column: u16,
    kind: u8,
    flags: u8,
    min_arguments: u8,
    max_arguments: u8,
}

pub struct Builder {
    files: Vec<FileStamp>,
    strings: Strings,
    symbols: Vec<SymbolRecord>,
    /// Per file, its sorted identifier hashes as delta varints.
    identifiers: Vec<Box<[u8]>>,
}

impl Builder {
    pub fn new(files: Vec<FileStamp>) -> Self {
        Self {
            identifiers: files.iter().map(|_| Box::default()).collect(),
            files,
            strings: Strings::default(),
            symbols: Vec::new(),
        }
    }

    pub fn add(&mut self, file: usize, contents: &FileSymbols) {
        for symbol in &contents.symbols {
            let record = SymbolRecord {
                name: self.strings.intern(&symbol.name),
                container: self.strings.intern(&symbol.container),
                type_name: self.strings.intern(&symbol.type_name),
                file: file as u32,
                line: symbol.line,
                column: symbol.column.min(u32::from(u16::MAX)) as u16,
                kind: symbol.kind as u8,
                flags: symbol.flags,
                min_arguments: symbol.min_arguments,
                max_arguments: symbol.max_arguments,
            };
            self.symbols.push(record);
        }
        let mut encoded = Vec::with_capacity(contents.identifiers.len() * 3);
        let mut previous = 0;
        for hash in &contents.identifiers {
            write_varint(&mut encoded, hash - previous);
            previous = *hash;
        }
        if let Some(slot) = self.identifiers.get_mut(file) {
            *slot = encoded.into_boxed_slice();
        }
    }

    pub fn write<W: Write + Seek>(mut self, output: &mut W) -> Result<()> {
        let mut offsets = [0u64; SECTIONS];
        output.write_all(&[0; HEADER_LENGTH])?;
        let mut position = HEADER_LENGTH as u64;

        offsets[Section::Files as usize] = position;
        for file in &self.files {
            let path = self.strings.intern(&file.path);
            output.write_all(&path.to_le_bytes())?;
            output.write_all(&0u32.to_le_bytes())?;
            output.write_all(&file.size.to_le_bytes())?;
            output.write_all(&file.modified.to_le_bytes())?;
        }
        position += (self.files.len() * FILE_RECORD) as u64;

        self.strings.offsets = HashMap::new();
        let blob = std::mem::take(&mut self.strings.blob);
        if u32::try_from(blob.len()).is_err() {
            bail!("too many symbols for one index");
        }
        offsets[Section::Strings as usize] = position;
        output.write_all(&blob)?;
        position += blob.len() as u64;

        self.symbols.sort_unstable_by(|left, right| {
            if left.name == right.name {
                return (left.file, left.line, left.column).cmp(&(
                    right.file,
                    right.line,
                    right.column,
                ));
            }
            string_at(&blob, left.name as usize)
                .cmp(string_at(&blob, right.name as usize))
                .then(left.name.cmp(&right.name))
        });
        offsets[Section::Names as usize] = position;
        let mut previous = None;
        for (index, symbol) in self.symbols.iter().enumerate() {
            if previous != Some(symbol.name) {
                previous = Some(symbol.name);
                output.write_all(&symbol.name.to_le_bytes())?;
                output.write_all(&(index as u32).to_le_bytes())?;
                position += NAME_RECORD as u64;
            }
        }
        offsets[Section::Symbols as usize] = position;
        for symbol in &self.symbols {
            let mut record = [0u8; SYMBOL_RECORD];
            record[0..4].copy_from_slice(&symbol.name.to_le_bytes());
            record[4..8].copy_from_slice(&symbol.container.to_le_bytes());
            record[8..12].copy_from_slice(&symbol.type_name.to_le_bytes());
            record[12..16].copy_from_slice(&symbol.file.to_le_bytes());
            record[16..20].copy_from_slice(&symbol.line.to_le_bytes());
            record[20..22].copy_from_slice(&symbol.column.to_le_bytes());
            record[22] = symbol.kind;
            record[23] = symbol.flags;
            record[24] = symbol.min_arguments;
            record[25] = symbol.max_arguments;
            output.write_all(&record)?;
        }
        position += (self.symbols.len() * SYMBOL_RECORD) as u64;
        drop(blob);
        self.symbols = Vec::new();

        offsets[Section::Postings as usize] = position;
        let mut terms: Vec<(u32, u64)> = Vec::new();
        let mut cursors = vec![(0usize, 0u32); self.identifiers.len()];
        let mut pairs: Vec<(u32, u32)> = Vec::new();
        let mut encoded = Vec::new();
        let mut postings_length = 0u64;
        for partition in 0..1u32 << PARTITION_BITS {
            pairs.clear();
            for (file, (bytes, (cursor, previous))) in
                self.identifiers.iter().zip(&mut cursors).enumerate()
            {
                while *cursor < bytes.len() {
                    let mut next = *cursor;
                    let hash = previous.wrapping_add(read_varint(bytes, &mut next));
                    if hash >> (32 - PARTITION_BITS) != partition {
                        break;
                    }
                    pairs.push((hash, file as u32));
                    *cursor = next;
                    *previous = hash;
                }
            }
            pairs.sort_unstable();
            let mut previous_hash = None;
            let mut previous_file = 0;
            encoded.clear();
            for (hash, file) in &pairs {
                if previous_hash != Some(*hash) {
                    previous_hash = Some(*hash);
                    previous_file = 0;
                    terms.push((*hash, postings_length + encoded.len() as u64));
                }
                write_varint(&mut encoded, file - previous_file);
                previous_file = *file;
            }
            output.write_all(&encoded)?;
            postings_length += encoded.len() as u64;
        }
        position += postings_length;

        offsets[Section::Terms as usize] = position;
        for (hash, offset) in &terms {
            output.write_all(&hash.to_le_bytes())?;
            output.write_all(&offset.to_le_bytes())?;
        }
        position += (terms.len() * TERM_RECORD) as u64;
        offsets[Section::End as usize] = position;

        output.seek(SeekFrom::Start(0))?;
        output.write_all(MAGIC)?;
        for offset in offsets {
            output.write_all(&offset.to_le_bytes())?;
        }
        output.flush()?;
        Ok(())
    }
}

fn write_varint(output: &mut Vec<u8>, mut value: u32) {
    while value >= 0x80 {
        output.push(value as u8 | 0x80);
        value >>= 7;
    }
    output.push(value as u8);
}

fn read_varint(bytes: &[u8], cursor: &mut usize) -> u32 {
    let mut value = 0;
    let mut shift = 0;
    while let Some(byte) = bytes.get(*cursor) {
        *cursor += 1;
        value |= u32::from(byte & 0x7f) << shift;
        shift += 7;
        if byte & 0x80 == 0 || shift > 28 {
            break;
        }
    }
    value
}

enum Data {
    Mapped(memmap2::Mmap),
    Owned(Vec<u8>),
}

/// A complete index of a set of files, on disk or in memory.
pub struct Segment {
    data: Data,
    offsets: [usize; SECTIONS],
}

impl Segment {
    pub fn open(path: &Path) -> Result<Self> {
        let file =
            std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
        // SAFETY: index files are written under a temporary name and never
        // changed once they have their final one.
        let map = unsafe { memmap2::Mmap::map(&file) }
            .with_context(|| format!("mapping {}", path.display()))?;
        Self::new(Data::Mapped(map)).with_context(|| format!("reading {}", path.display()))
    }

    pub fn in_memory(builder: Builder) -> Result<Self> {
        let mut output = std::io::Cursor::new(Vec::new());
        builder.write(&mut output)?;
        Self::new(Data::Owned(output.into_inner()))
    }

    fn new(data: Data) -> Result<Self> {
        let mut segment = Self {
            data,
            offsets: [0; SECTIONS],
        };
        let bytes = segment.bytes();
        if bytes.len() < HEADER_LENGTH || &bytes[..8] != MAGIC {
            bail!("not an index this version can read");
        }
        let mut offsets = [0; SECTIONS];
        for (index, offset) in offsets.iter_mut().enumerate() {
            *offset = segment.number64(8 + index * 8) as usize;
        }
        if offsets[Section::End as usize] != bytes.len() {
            bail!("the index is incomplete");
        }
        segment.offsets = offsets;
        Ok(segment)
    }

    fn bytes(&self) -> &[u8] {
        match &self.data {
            Data::Mapped(map) => map,
            Data::Owned(bytes) => bytes,
        }
    }

    fn number(&self, offset: usize) -> u32 {
        self.bytes()
            .get(offset..offset + 4)
            .and_then(|bytes| bytes.try_into().ok())
            .map_or(0, u32::from_le_bytes)
    }

    fn number64(&self, offset: usize) -> u64 {
        self.bytes()
            .get(offset..offset + 8)
            .and_then(|bytes| bytes.try_into().ok())
            .map_or(0, u64::from_le_bytes)
    }

    fn start(&self, section: Section) -> usize {
        self.offsets[section as usize]
    }

    fn string(&self, offset: u32) -> &str {
        let strings = self
            .bytes()
            .get(self.start(Section::Strings)..)
            .unwrap_or(&[]);
        std::str::from_utf8(string_at(strings, offset as usize)).unwrap_or("")
    }

    pub fn file_count(&self) -> usize {
        (self.start(Section::Strings) - self.start(Section::Files)) / FILE_RECORD
    }

    pub fn name_count(&self) -> usize {
        (self.start(Section::Symbols) - self.start(Section::Names)) / NAME_RECORD
    }

    pub fn symbol_count(&self) -> usize {
        (self.start(Section::Postings) - self.start(Section::Symbols)) / SYMBOL_RECORD
    }

    pub fn path(&self, file: usize) -> &str {
        self.string(self.number(self.start(Section::Files) + file * FILE_RECORD))
    }

    pub fn stamp(&self, file: usize) -> FileStamp {
        let record = self.start(Section::Files) + file * FILE_RECORD;
        FileStamp {
            path: self.path(file).to_string(),
            size: self.number64(record + 8),
            modified: self.number64(record + 16),
        }
    }

    pub fn name(&self, index: usize) -> &str {
        self.string(self.number(self.start(Section::Names) + index * NAME_RECORD))
    }

    /// The names whose first bytes are `start`, as a range of indexes.
    pub fn names_starting_with(&self, start: &[u8]) -> std::ops::Range<usize> {
        let count = self.name_count();
        let head = |index: usize| {
            let name = self.name(index).as_bytes();
            &name[..name.len().min(start.len())]
        };
        let first = partition_point(count, |index| head(index) < start);
        first..partition_point(count, |index| head(index) <= start)
    }

    /// The range of symbols that have the name at `index`.
    pub fn symbols_of_name(&self, index: usize) -> std::ops::Range<usize> {
        let first = |index: usize| {
            if index >= self.name_count() {
                self.symbol_count()
            } else {
                self.number(self.start(Section::Names) + index * NAME_RECORD + 4) as usize
            }
        };
        first(index)..first(index + 1)
    }

    pub fn symbols_named(&self, name: &str) -> std::ops::Range<usize> {
        let count = self.name_count();
        let first = partition_point(count, |index| self.name(index) < name);
        let mut last = first;
        while last < count && self.name(last) == name {
            last += 1;
        }
        if first == last {
            return 0..0;
        }
        self.symbols_of_name(first).start..self.symbols_of_name(last - 1).end
    }

    fn symbol_record(&self, index: usize) -> usize {
        self.start(Section::Symbols) + index * SYMBOL_RECORD
    }

    pub fn symbol_file(&self, index: usize) -> usize {
        self.number(self.symbol_record(index) + 12) as usize
    }

    pub fn symbol_kind(&self, index: usize) -> SymbolKind {
        let kind = self
            .bytes()
            .get(self.symbol_record(index) + 22)
            .copied()
            .unwrap_or(0);
        SymbolKind::ALL
            .get(usize::from(kind))
            .copied()
            .unwrap_or(SymbolKind::Variable)
    }

    pub fn symbol_flags(&self, index: usize) -> u8 {
        (self.number(self.symbol_record(index) + 20) >> 24) as u8
    }

    pub fn symbol(&self, index: usize) -> Symbol {
        let record = self.symbol_record(index);
        let position = self.number(record + 20);
        let arguments = self.number(record + 24);
        Symbol {
            name: self.string(self.number(record)).to_string(),
            container: self.string(self.number(record + 4)).to_string(),
            type_name: self.string(self.number(record + 8)).to_string(),
            kind: self.symbol_kind(index),
            flags: (position >> 24) as u8,
            line: self.number(record + 16),
            column: position & 0xffff,
            min_arguments: arguments as u8,
            max_arguments: (arguments >> 8) as u8,
        }
    }

    /// Files that contain the identifier, plus a rare extra from a hash collision.
    pub fn files_mentioning(&self, identifier: &str) -> Vec<usize> {
        let hash = identifier_hash(identifier.as_bytes());
        let terms = self.start(Section::Terms);
        let count = (self.start(Section::End) - terms) / TERM_RECORD;
        let index = partition_point(count, |index| {
            self.number(terms + index * TERM_RECORD) < hash
        });
        if index == count || self.number(terms + index * TERM_RECORD) != hash {
            return Vec::new();
        }
        let start = self.number64(terms + index * TERM_RECORD + 4) as usize;
        let end = if index + 1 == count {
            terms - self.start(Section::Postings)
        } else {
            self.number64(terms + (index + 1) * TERM_RECORD + 4) as usize
        };
        let base = self.start(Section::Postings);
        let bytes = self.bytes().get(base + start..base + end).unwrap_or(&[]);
        let mut files = Vec::new();
        let mut cursor = 0;
        let mut file = 0;
        while cursor < bytes.len() {
            file += read_varint(bytes, &mut cursor);
            files.push(file as usize);
        }
        files
    }
}

fn partition_point(count: usize, is_before: impl Fn(usize) -> bool) -> usize {
    let mut low = 0;
    let mut high = count;
    while low < high {
        let middle = low + (high - low) / 2;
        if is_before(middle) {
            low = middle + 1;
        } else {
            high = middle;
        }
    }
    low
}
