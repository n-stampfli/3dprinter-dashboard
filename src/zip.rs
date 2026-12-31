//! zipfile.ZipFile as far as the server uses it: open, names, read one member; and writing the small layout zip.
//! The checks and their order are CPython 3.13's, so that the same files are accepted. bzip2 and lzma members
//! are refused (Python reads them).

use crate::exc::{Exc, Kind, R, fail};
use miniz_oxide::deflate::core::CompressorOxide;
use miniz_oxide::deflate::stream::deflate;
use miniz_oxide::inflate::stream::{InflateState, inflate};
use miniz_oxide::{DataFormat, MZError, MZFlush, MZStatus};
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// Central directories beyond this are refused (Python would need gigabytes for them).
const MAX_ENTRIES: usize = 200_000;
/// Likewise for the bytes of a directory: every name in it is held, twice or more. 200,000 usual entries fit.
const MAX_DIRECTORY: u64 = 32 << 20;
/// What one inflate call of Python would look at before it stops.
const CHECKED: u64 = 1 << 30;

const CP437: &str = "ÇüéâäàåçêëèïîìÄÅÉæÆôöòûùÿÖÜ¢£¥₧ƒáíóúñÑªº¿⌐¬½¼¡«»░▒▓│┤╡╢╖╕╣║╗╝╜╛┐└┴┬├─┼╞╟╚╔╩╦╠═╬╧╨╤╥╙╘╒╓╫╪┘┌█▄▌▐▀αßΓπΣσµτΦΘΩδ∞φε∩≡±≥≤⌠⌡÷≈°∙·√ⁿ²■\u{a0}";

fn bad<T>(msg: impl Into<String>) -> R<T> {
    fail(Kind::BadZip, msg)
}

fn crc_tables() -> &'static [[u32; 256]; 8] {
    static T: std::sync::OnceLock<[[u32; 256]; 8]> = std::sync::OnceLock::new();
    T.get_or_init(|| {
        let mut t = [[0u32; 256]; 8];
        for (i, entry) in t[0].iter_mut().enumerate() {
            let mut c = i as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 { 0xedb8_8320 ^ (c >> 1) } else { c >> 1 };
            }
            *entry = c;
        }
        for i in 0..256 {
            for k in 1..8 {
                t[k][i] = (t[k - 1][i] >> 8) ^ t[0][(t[k - 1][i] & 255) as usize];
            }
        }
        t
    })
}

pub fn crc32(mut crc: u32, data: &[u8]) -> u32 {
    let t = crc_tables();
    crc = !crc;
    let (chunks, rest) = data.as_chunks::<8>();
    for c in chunks {
        let low = u32::from_le_bytes([c[0], c[1], c[2], c[3]]) ^ crc;
        crc = t[7][(low & 255) as usize]
            ^ t[6][((low >> 8) & 255) as usize]
            ^ t[5][((low >> 16) & 255) as usize]
            ^ t[4][(low >> 24) as usize]
            ^ t[3][c[4] as usize]
            ^ t[2][c[5] as usize]
            ^ t[1][c[6] as usize]
            ^ t[0][c[7] as usize];
    }
    for &b in rest {
        crc = (crc >> 8) ^ t[0][((crc ^ u32::from(b)) & 255) as usize];
    }
    !crc
}

fn le(b: &[u8], at: usize, n: usize) -> u64 {
    b.get(at..at + n).map_or(0, |s| s.iter().rev().fold(0, |v, &x| (v << 8) | u64::from(x)))
}

fn decode_name(raw: &[u8], utf8: bool) -> R<String> {
    if utf8 {
        return String::from_utf8(raw.to_vec()).map_err(|_| Exc::new(Kind::Value, "'utf-8' codec can't decode a file name"));
    }
    let high: Vec<char> = CP437.chars().collect();
    Ok(raw.iter().map(|&b| if b < 128 { char::from(b) } else { high[usize::from(b - 128)] }).collect())
}

struct Entry {
    orig: String,
    flags: u16,
    method: u16,
    crc: u32,
    compressed: u64,
    size: u64,
    offset: i64,
    end: i64,
}

pub struct Archive {
    file: File,
    len: u64,
    entries: Vec<Entry>,
    names: HashMap<String, usize>,
}

/// Up to `n` bytes at `pos`.
fn read_at(file: &mut File, pos: u64, n: usize) -> R<Vec<u8>> {
    file.seek(SeekFrom::Start(pos))?;
    let mut out = Vec::new();
    file.take(n as u64).read_to_end(&mut out)?;
    Ok(out)
}

/// (central directory size, offset, position of the end record); None: not a zip.
fn end_record(file: &mut File, len: u64) -> R<Option<(u64, u64, u64)>> {
    if len < 22 {
        return Ok(None);
    }
    let last = read_at(file, len - 22, 22)?;
    let (record, at) = if last.starts_with(b"PK\x05\x06") && last.ends_with(&[0, 0]) {
        (last, len - 22)
    } else {
        let from = len.saturating_sub(65535 + 22);
        let data = read_at(file, from, 65535 + 22)?;
        let Some(start) = data.windows(4).rposition(|w| w == b"PK\x05\x06") else { return Ok(None) };
        let Some(record) = data.get(start..start + 22) else { return Ok(None) };
        (record.to_vec(), from + start as u64)
    };
    let (mut size, mut offset, mut location) = (le(&record, 12, 4), le(&record, 16, 4), at);
    // zip64
    if at >= 20 {
        let locator = read_at(file, at - 20, 20)?;
        if locator.starts_with(b"PK\x06\x07") {
            if le(&locator, 4, 4) != 0 || le(&locator, 16, 4) > 1 {
                return bad("zipfiles that span multiple disks are not supported");
            }
            let reloff = le(&locator, 8, 8);
            let Some(mut offset64) = (at - 20).checked_sub(56) else { return bad("Corrupt zip64 end of central directory locator") };
            if reloff > offset64 {
                return bad("Corrupt zip64 end of central directory locator");
            }
            let mut extra = offset64 - reloff;
            let mut data = read_at(file, reloff, 56)?;
            if data.len() != 56 {
                return Ok(None);
            }
            if !data.starts_with(b"PK\x06\x06") && reloff != offset64 {
                extra = 0;
                data = read_at(file, offset64, 56)?;
                if data.len() != 56 {
                    return Ok(None);
                }
            }
            if !data.starts_with(b"PK\x06\x06") {
                return bad("Zip64 end of central directory record not found");
            }
            let (sz, dirsize, diroffset) = (le(&data, 4, 8), le(&data, 40, 8), le(&data, 48, 8));
            if diroffset.checked_add(dirsize) != Some(reloff) || sz.checked_add(12) != 56u64.checked_add(extra) {
                return bad("Corrupt zip64 end of central directory record");
            }
            offset64 -= extra;
            (size, offset, location) = (dirsize, diroffset, offset64);
        }
    }
    Ok(Some((size, offset, location)))
}

impl Archive {
    pub fn open(path: &Path) -> R<Archive> {
        let mut file = File::open(path)?;
        let len = file.metadata()?.len();
        let not_zip = || Exc::new(Kind::BadZip, "File is not a zip file");
        let (size_cd, offset_cd, location) = match end_record(&mut file, len) {
            Ok(Some(r)) => r,
            Ok(None) => return Err(not_zip()),
            Err(e) if e.kind == Kind::Os => return Err(not_zip()),
            Err(e) => return Err(e),
        };
        if size_cd > MAX_DIRECTORY {
            return bad("too many files in this zip");
        }
        let start = i128::from(location) - i128::from(size_cd);
        let Ok(start) = u64::try_from(start) else { return bad("Bad offset for central directory") };
        let concat = i128::from(start) - i128::from(offset_cd);
        let mut dir = std::io::BufReader::new(file);
        dir.seek(SeekFrom::Start(start))?;
        let mut dir = dir.take(size_cd);
        let mut entries: Vec<Entry> = Vec::new();
        let mut names = HashMap::new();
        let mut total = 0u64;
        let mut take = |n: usize| -> R<Vec<u8>> {
            let mut out = Vec::with_capacity(n.min(1 << 16));
            (&mut dir).take(n as u64).read_to_end(&mut out)?;
            Ok(out)
        };
        while total < size_cd {
            let head = take(46)?;
            if head.len() != 46 {
                return bad("Truncated central directory");
            }
            if !head.starts_with(b"PK\x01\x02") {
                return bad("Bad magic number for central directory");
            }
            let (name_len, extra_len, comment_len) = (le(&head, 28, 2) as usize, le(&head, 30, 2) as usize, le(&head, 32, 2) as usize);
            let raw = take(name_len)?;
            let flags = le(&head, 8, 2) as u16;
            let orig = decode_name(&raw, flags & 0x800 != 0)?;
            let mut name = orig.split('\0').next().unwrap_or("").to_string();
            let extra = take(extra_len)?;
            take(comment_len)?;
            if head[6] > 63 {
                return fail(Kind::Other, format!("zip file version {}.{}", head[6] / 10, head[6] % 10));
            }
            let (mut compressed, mut size, mut offset) = (le(&head, 20, 4), le(&head, 24, 4), le(&head, 42, 4));
            let mut rest: &[u8] = &extra;
            while rest.len() >= 4 {
                let (kind, ln) = (le(rest, 0, 2), le(rest, 2, 2) as usize);
                if ln + 4 > rest.len() {
                    return bad(format!("Corrupt extra field {kind:04x} (size={ln})"));
                }
                let mut data = &rest[4..ln + 4];
                if kind == 1 {
                    let mut field = |value: &mut u64, wanted: bool, what: &str| -> R<()> {
                        if wanted {
                            let Some(bytes) = data.get(..8) else { return bad(format!("Corrupt zip64 extra field. {what} not found.")) };
                            *value = le(bytes, 0, 8);
                            data = &data[8..];
                        }
                        Ok(())
                    };
                    let wanted = size == 0xffff_ffff;
                    field(&mut size, wanted, "File size")?;
                    let wanted = compressed == 0xffff_ffff;
                    field(&mut compressed, wanted, "Compress size")?;
                    let wanted = offset == 0xffff_ffff;
                    field(&mut offset, wanted, "Header offset")?;
                } else if kind == 0x7075 {
                    if data.len() < 5 {
                        return bad("Corrupt unicode path extra field (0x7075)");
                    }
                    if data[0] == 1 && le(data, 1, 4) == u64::from(crc32(0, &raw)) {
                        let Ok(text) = std::str::from_utf8(&data[5..]) else {
                            return bad("Corrupt unicode path extra field (0x7075): invalid utf-8 bytes");
                        };
                        if !text.is_empty() {
                            name = text.split('\0').next().unwrap_or("").to_string();
                        }
                    }
                }
                rest = &rest[ln + 4..];
            }
            let offset = i64::try_from(i128::from(offset) + concat).unwrap_or(i64::MAX);
            if entries.len() >= MAX_ENTRIES {
                return bad("too many files in this zip");
            }
            names.insert(name, entries.len());
            entries.push(Entry {
                orig,
                flags,
                method: le(&head, 10, 2) as u16,
                crc: le(&head, 16, 4) as u32,
                compressed,
                size,
                offset,
                end: 0,
            });
            total += 46 + (name_len + extra_len + comment_len) as u64;
        }
        let mut order: Vec<usize> = (0..entries.len()).collect();
        order.sort_by_key(|&i| entries[i].offset);
        let mut end = i64::try_from(start).unwrap_or(i64::MAX);
        for &i in order.iter().rev() {
            entries[i].end = end;
            end = entries[i].offset;
        }
        let file = dir.into_inner().into_inner();
        Ok(Archive { file, len, entries, names })
    }

    /// The names (each once).
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.names.keys().map(String::as_str)
    }

    pub fn has(&self, name: &str) -> bool {
        self.names.contains_key(name)
    }

    /// z.read(name), for a member of at most `max` bytes: None for a larger one, which is not unpacked at all.
    /// (Never more than the size the directory states comes out, so that size is the one to look at.)
    pub fn read(&mut self, name: &str, max: u64) -> R<Option<Vec<u8>>> {
        let Some(&i) = self.names.get(name) else { return fail(Kind::Key, format!("\"There is no item named '{name}' in the archive\"")) };
        let e = &self.entries[i];
        let Ok(mut pos) = u64::try_from(e.offset) else { return fail(Kind::Os, "[Errno 22] Invalid argument") };
        let head = read_at(&mut self.file, pos.min(self.len), 30)?;
        if head.len() != 30 {
            return bad("Truncated file header");
        }
        if !head.starts_with(b"PK\x03\x04") {
            return bad("Bad magic number for file header");
        }
        let (name_len, extra_len) = (le(&head, 26, 2) as usize, le(&head, 28, 2));
        let raw = read_at(&mut self.file, pos + 30, name_len)?;
        pos += 30 + raw.len() as u64 + extra_len;
        if e.flags & 0x20 != 0 {
            return fail(Kind::Other, "compressed patched data (flag bit 5)");
        }
        if e.flags & 0x40 != 0 {
            return fail(Kind::Other, "strong encryption (flag bit 6)");
        }
        if decode_name(&raw, le(&head, 6, 2) & 0x800 != 0)? != e.orig {
            return bad(format!("File name in directory '{}' and header differ.", e.orig));
        }
        if i128::from(pos) + i128::from(e.compressed) > i128::from(e.end) && e.end != e.offset {
            return bad(format!("Overlapped entries: '{}' (possible zip bomb)", e.orig));
        }
        if e.flags & 1 != 0 {
            return fail(Kind::Runtime, format!("File '{name}' is encrypted, password required for extraction"));
        }
        if !matches!(e.method, 0 | 8) {
            return fail(Kind::Other, "That compression method is not supported");
        }
        if e.size > max {
            return Ok(None);
        }
        self.file.seek(SeekFrom::Start(pos.min(self.len)))?;
        let available = self.len.saturating_sub(pos).min(e.compressed);
        let truncated = available < e.compressed;
        let mut source = (&mut self.file).take(available);
        // at once: a growing buffer would be copied, and end up larger than the member
        let mut out = Vec::with_capacity(e.size.min(256 << 20) as usize);
        if e.method == 0 {
            (&mut source).take(e.size.min(available)).read_to_end(&mut out)?;
            if truncated && e.size > available {
                return fail(Kind::Other, "EOFError");
            }
        } else {
            let mut state = InflateState::new_boxed(DataFormat::Raw);
            let mut input = vec![0u8; 64 * 1024];
            let mut chunk = vec![0u8; 64 * 1024];
            let mut produced = 0u64;
            let mut ended = false;
            'stream: loop {
                let n = source.read(&mut input)?;
                if n == 0 {
                    break;
                }
                let mut rest = &input[..n];
                loop {
                    let r = inflate(&mut state, rest, &mut chunk, MZFlush::None);
                    rest = &rest[r.bytes_consumed..];
                    let keep = (e.size - out.len() as u64).min(r.bytes_written as u64) as usize;
                    out.extend_from_slice(&chunk[..keep]);
                    produced += r.bytes_written as u64;
                    match r.status {
                        Ok(MZStatus::StreamEnd) => {
                            ended = true;
                            break 'stream;
                        }
                        Ok(_) if produced > CHECKED => break 'stream,
                        Ok(_) if rest.is_empty() && r.bytes_written < chunk.len() => break,
                        Ok(_) if r.bytes_consumed == 0 && r.bytes_written == 0 => break,
                        Ok(_) => {}
                        Err(MZError::Buf) => break,
                        Err(_) => return fail(Kind::Other, "Error -3 while decompressing data: invalid compressed data"),
                    }
                }
            }
            if !ended && truncated && (out.len() as u64) < e.size {
                return fail(Kind::Other, "EOFError");
            }
        }
        if crc32(0, &out) != e.crc {
            return bad(format!("Bad CRC-32 for file '{name}'"));
        }
        Ok(Some(out))
    }
}

/// One member on its way into a new zip: what is written is compressed and passed on at once.
pub struct Member<W: std::io::Write> {
    out: W,
    deflate: Box<CompressorOxide>,
    chunk: Vec<u8>,
    crc: u32,
    size: u64,
    packed: u64,
}

impl<W: std::io::Write> Member<W> {
    fn push(&mut self, mut data: &[u8], flush: MZFlush) -> std::io::Result<()> {
        loop {
            let r = deflate(&mut self.deflate, data, &mut self.chunk, flush);
            data = &data[r.bytes_consumed..];
            self.out.write_all(&self.chunk[..r.bytes_written])?;
            self.packed += r.bytes_written as u64;
            match r.status {
                Ok(MZStatus::StreamEnd) => return Ok(()),
                Ok(_) if flush != MZFlush::Finish && data.is_empty() && r.bytes_written < self.chunk.len() => return Ok(()),
                Ok(_) => {}
                Err(MZError::Buf) if flush != MZFlush::Finish && data.is_empty() => return Ok(()),
                Err(_) => return Err(std::io::Error::other("compression failed")),
            }
        }
    }
}

impl<W: std::io::Write> std::io::Write for Member<W> {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.crc = crc32(self.crc, data);
        self.size += data.len() as u64;
        self.push(data, MZFlush::None)?;
        Ok(data.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A new zip with deflated members (ZipFile(path, "w", ZIP_DEFLATED) + writestr): `members`, then `last`, whose
/// content `content` writes piece by piece.
pub fn write(
    path: &Path,
    members: &[(&str, &[u8])],
    last: &str,
    content: impl FnOnce(&mut dyn std::io::Write) -> std::io::Result<()>,
) -> R<()> {
    use std::io::Write;
    let mut out = std::io::BufWriter::new(File::create(path)?);
    let mut central = Vec::new();
    let mut offset = 0u64;
    let big = || Exc::new(Kind::Other, "the layout is too large for a zip");
    let mut content = Some(content);
    let all = members.iter().map(|&(name, data)| (name, Some(data))).chain([(last, None)]);
    for (name, data) in all {
        let name_len = u16::try_from(name.len()).map_err(|_| big())?;
        // checksum and sizes are written over the zeros afterwards
        let mut common = Vec::new();
        common.extend_from_slice(&20u16.to_le_bytes());
        common.extend_from_slice(&[0, 0, 8, 0, 0, 0, 0x21, 0]); // flags, deflate, time, date 1980-01-01
        common.extend_from_slice(&[0; 12]);
        common.extend_from_slice(&name_len.to_le_bytes());
        common.extend_from_slice(&[0, 0]); // no extra field
        out.write_all(b"PK\x03\x04")?;
        out.write_all(&common)?;
        out.write_all(name.as_bytes())?;
        let mut deflate = Box::<CompressorOxide>::default();
        deflate.set_format_and_level(DataFormat::Raw, 6);
        let mut member = Member { out: &mut out, deflate, chunk: vec![0; 64 * 1024], crc: 0, size: 0, packed: 0 };
        match data {
            Some(data) => member.write_all(data)?,
            None => {
                if let Some(content) = content.take() {
                    content(&mut member)?;
                }
            }
        }
        member.push(&[], MZFlush::Finish)?;
        let (crc, packed, size) = (member.crc, member.packed, member.size);
        let mut known = Vec::new();
        known.extend_from_slice(&crc.to_le_bytes());
        known.extend_from_slice(&u32::try_from(packed).map_err(|_| big())?.to_le_bytes());
        known.extend_from_slice(&u32::try_from(size).map_err(|_| big())?.to_le_bytes());
        common[10..22].copy_from_slice(&known);
        out.seek(SeekFrom::Start(offset + 14))?;
        out.write_all(&known)?;
        out.seek(SeekFrom::End(0))?;
        central.extend_from_slice(b"PK\x01\x02");
        central.extend_from_slice(&[20, 3]);
        central.extend_from_slice(&common);
        central.extend_from_slice(&[0; 6]); // comment, disk, internal attributes
        central.extend_from_slice(&(0o600u32 << 16).to_le_bytes());
        central.extend_from_slice(&u32::try_from(offset).map_err(|_| big())?.to_le_bytes());
        central.extend_from_slice(name.as_bytes());
        offset += 30 + name.len() as u64 + packed;
    }
    out.write_all(&central)?;
    out.write_all(b"PK\x05\x06\0\0\0\0")?;
    let count = members.len() as u16 + 1;
    out.write_all(&count.to_le_bytes())?;
    out.write_all(&count.to_le_bytes())?;
    out.write_all(&(central.len() as u32).to_le_bytes())?;
    out.write_all(&(offset as u32).to_le_bytes())?;
    out.write_all(&[0, 0])?;
    out.flush()?;
    Ok(())
}
