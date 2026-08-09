//! A zip writer and reader for `mutants.out.zip`.
//!
//! ## Why a zip at all
//!
//! Bazel probes every file in `$TEST_UNDECLARED_OUTPUTS_DIR` with `file(1)` to
//! decide the manifest's MIME types. A campaign leaves roughly `2N + 9` files
//! there -- a log and a diff per mutant -- so a remote executor whose image has
//! no `file` binary prints `test-setup.sh: line 331: file: command not found`
//! hundreds of times per shard. Handing Bazel a single archive makes that at
//! most one line, and gives a person one thing to download.
//!
//! ## Why hand-rolled
//!
//! The runner has no third-party dependencies beyond what the campaign itself
//! needs, and this is the whole of what we use: stored (uncompressed) entries,
//! written once, read back only from archives we wrote. Bazel compresses the
//! outer `outputs.zip` anyway, so a deflate implementation would buy nothing
//! but a dependency. Shelling out to `zip` is not an option either: the
//! executors that motivated this do not have `file`, let alone `zip`.
//!
//! Deliberately not supported: compression (on read, a compressed entry is an
//! error rather than silently wrong data), encryption, and multi-disk archives.
//! An entry, or an archive, that would reach 4 GiB is refused rather than
//! written truncated: entry offsets are 32-bit here, and a wrapped offset
//! produces an archive that looks well-formed and reads back as garbage. Zip64
//! is written for the end-of-central-directory records, which is what an
//! archive with more than 65,535 entries needs.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const LOCAL_HEADER_SIGNATURE: u32 = 0x0403_4b50;
const CENTRAL_HEADER_SIGNATURE: u32 = 0x0201_4b50;
const EOCD_SIGNATURE: u32 = 0x0605_4b50;
const ZIP64_EOCD_SIGNATURE: u32 = 0x0606_4b50;
const ZIP64_LOCATOR_SIGNATURE: u32 = 0x0706_4b50;

/// Bit 11 of the general-purpose flags: entry names are UTF-8.
const UTF8_NAME_FLAG: u16 = 0x0800;

/// The version needed to extract a stored entry.
const VERSION_STORED: u16 = 20;

/// DOS date for 1980-01-01, the earliest a zip can express.
///
/// A constant rather than the file's mtime: the archive is a report artifact,
/// and a timestamp is one more thing that makes two identical runs differ.
const DOS_DATE: u16 = 0x0021;
const DOS_TIME: u16 = 0;

/// The largest value the 32-bit size and offset fields can hold.
const U32_MAX: u64 = u32::MAX as u64;

/// One entry, as the central directory describes it.
struct Entry {
    name: String,
    crc32: u32,
    size: u64,
    local_header_offset: u64,
}

/// Write `dir` into `archive` as a zip, with every path prefixed by `prefix`.
///
/// `prefix` is what an unzip reproduces: passing `"mutants.out"` for a
/// directory whose contents are `outcomes.json` and `log/0000_x.log` gives an
/// archive that extracts to `mutants.out/outcomes.json` and
/// `mutants.out/log/0000_x.log`, which is the tree this used to write
/// directly.
///
/// Empty directories are not stored. Every directory this writes has files in
/// it, and a reader that recreates paths gets them back either way.
pub fn write_dir(dir: &Path, prefix: &str, archive: &Path) -> Result<(), String> {
    let mut files = Vec::new();
    collect_files(dir, PathBuf::new(), &mut files)?;
    // Sorted so that two runs over the same tree produce the same archive, and
    // so the central directory reads in an order a person can scan.
    files.sort();

    let file = File::create(archive)
        .map_err(|e| format!("Failed to create {}: {}", archive.display(), e))?;
    let mut out = BufWriter::new(file);
    let mut offset: u64 = 0;
    let mut entries: Vec<Entry> = Vec::with_capacity(files.len());

    for relative in &files {
        let source = dir.join(relative);
        let content =
            fs::read(&source).map_err(|e| format!("Failed to read {}: {}", source.display(), e))?;
        let size = content.len() as u64;
        let name = entry_name(prefix, relative);

        // Compared against the sentinel rather than under it: `0xFFFFFFFF` in a
        // size or offset field *means* "see the zip64 record", which this does
        // not write per entry.
        if size >= U32_MAX {
            return Err(format!(
                "{} is {} bytes, which is too large for a zip entry",
                source.display(),
                size
            ));
        }
        // Entry offsets are 32-bit, so an archive that passes 4 GiB would
        // record wrapped ones -- and an archive whose central directory points
        // into the middle of somebody else's data reads back as garbage while
        // looking perfectly well-formed. Refusing is the honest answer.
        if offset + local_header_len(name.len()) + size >= U32_MAX {
            return Err(format!(
                "the archive passes 4 GiB at {}, which is further than an entry offset reaches",
                source.display()
            ));
        }

        let crc32 = crc32(&content);
        let local_header_offset = offset;

        write_local_header(&mut out, &name, crc32, size)?;
        write_all(&mut out, &content)?;
        offset += local_header_len(name.len()) + size;

        entries.push(Entry {
            name,
            crc32,
            size,
            local_header_offset,
        });
    }

    let central_offset = offset;
    let mut central_size: u64 = 0;
    for entry in &entries {
        write_central_header(&mut out, entry)?;
        central_size += central_header_len(entry.name.len());
    }
    write_end_of_central_directory(&mut out, entries.len() as u64, central_size, central_offset)?;

    out.flush()
        .map_err(|e| format!("Failed to write {}: {}", archive.display(), e))?;
    Ok(())
}

/// Every file under `dir`, as paths relative to it.
fn collect_files(dir: &Path, relative: PathBuf, out: &mut Vec<PathBuf>) -> Result<(), String> {
    let entries =
        fs::read_dir(dir).map_err(|e| format!("Failed to read {}: {}", dir.display(), e))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("Failed to read {}: {}", dir.display(), e))?;
        let name = entry.file_name();
        let child_relative = relative.join(&name);
        // Symlinks are followed, not stored: nothing the runner writes is a
        // symlink, and a broken one in the tree should not fail the report.
        let metadata = match fs::metadata(entry.path()) {
            Ok(metadata) => metadata,
            Err(_) => continue,
        };
        if metadata.is_dir() {
            collect_files(&dir.join(&name), child_relative, out)?;
        } else if metadata.is_file() {
            out.push(child_relative);
        }
    }
    Ok(())
}

/// A zip entry name: forward slashes, whatever the platform separator is.
fn entry_name(prefix: &str, relative: &Path) -> String {
    let mut name = String::from(prefix);
    for component in relative.components() {
        if !name.is_empty() {
            name.push('/');
        }
        name.push_str(&component.as_os_str().to_string_lossy());
    }
    name
}

fn local_header_len(name_len: usize) -> u64 {
    30 + name_len as u64
}

fn central_header_len(name_len: usize) -> u64 {
    46 + name_len as u64
}

fn write_all(out: &mut impl Write, bytes: &[u8]) -> Result<(), String> {
    out.write_all(bytes)
        .map_err(|e| format!("Failed to write archive: {}", e))
}

fn write_u16(out: &mut impl Write, value: u16) -> Result<(), String> {
    write_all(out, &value.to_le_bytes())
}

fn write_u32(out: &mut impl Write, value: u32) -> Result<(), String> {
    write_all(out, &value.to_le_bytes())
}

fn write_u64(out: &mut impl Write, value: u64) -> Result<(), String> {
    write_all(out, &value.to_le_bytes())
}

fn write_local_header(
    out: &mut impl Write,
    name: &str,
    crc32: u32,
    size: u64,
) -> Result<(), String> {
    write_u32(out, LOCAL_HEADER_SIGNATURE)?;
    write_u16(out, VERSION_STORED)?;
    write_u16(out, UTF8_NAME_FLAG)?;
    write_u16(out, 0)?; // Stored.
    write_u16(out, DOS_TIME)?;
    write_u16(out, DOS_DATE)?;
    write_u32(out, crc32)?;
    write_u32(out, size as u32)?; // Compressed size: stored, so the same.
    write_u32(out, size as u32)?;
    write_u16(out, name.len() as u16)?;
    write_u16(out, 0)?; // No extra field.
    write_all(out, name.as_bytes())
}

fn write_central_header(out: &mut impl Write, entry: &Entry) -> Result<(), String> {
    write_u32(out, CENTRAL_HEADER_SIGNATURE)?;
    write_u16(out, VERSION_STORED)?; // Version made by.
    write_u16(out, VERSION_STORED)?;
    write_u16(out, UTF8_NAME_FLAG)?;
    write_u16(out, 0)?; // Stored.
    write_u16(out, DOS_TIME)?;
    write_u16(out, DOS_DATE)?;
    write_u32(out, entry.crc32)?;
    write_u32(out, entry.size as u32)?;
    write_u32(out, entry.size as u32)?;
    write_u16(out, entry.name.len() as u16)?;
    write_u16(out, 0)?; // No extra field.
    write_u16(out, 0)?; // No comment.
    write_u16(out, 0)?; // Disk number.
    write_u16(out, 0)?; // Internal attributes.
                        // External attributes: regular file, 0644, in the high two bytes where
                        // Unix unzips look for a mode.
    write_u32(out, 0o100_644 << 16)?;
    write_u32(out, entry.local_header_offset as u32)?;
    write_all(out, entry.name.as_bytes())
}

/// The end-of-central-directory records, with zip64 ones when needed.
///
/// The 16- and 32-bit fields saturate to their all-ones sentinel and the real
/// values go in the zip64 record, which is what the format says to do and what
/// every reader that handles large archives expects.
fn write_end_of_central_directory(
    out: &mut impl Write,
    entry_count: u64,
    central_size: u64,
    central_offset: u64,
) -> Result<(), String> {
    // `>=`, not `>`: the all-ones value is the sentinel that says "the real
    // one is in the zip64 record", so an archive that lands exactly on it
    // still needs that record written.
    let needs_zip64 =
        entry_count >= u16::MAX as u64 || central_size >= U32_MAX || central_offset >= U32_MAX;

    if needs_zip64 {
        let zip64_eocd_offset = central_offset + central_size;
        write_u32(out, ZIP64_EOCD_SIGNATURE)?;
        write_u64(out, 44)?; // Size of the rest of this record.
        write_u16(out, 45)?; // Version made by: zip64.
        write_u16(out, 45)?; // Version needed.
        write_u32(out, 0)?; // This disk.
        write_u32(out, 0)?; // Disk with the central directory.
        write_u64(out, entry_count)?;
        write_u64(out, entry_count)?;
        write_u64(out, central_size)?;
        write_u64(out, central_offset)?;

        write_u32(out, ZIP64_LOCATOR_SIGNATURE)?;
        write_u32(out, 0)?; // Disk with the zip64 record.
        write_u64(out, zip64_eocd_offset)?;
        write_u32(out, 1)?; // Total disks.
    }

    let count_field = entry_count.min(u16::MAX as u64) as u16;
    write_u32(out, EOCD_SIGNATURE)?;
    write_u16(out, 0)?; // This disk.
    write_u16(out, 0)?; // Disk with the central directory.
    write_u16(out, count_field)?;
    write_u16(out, count_field)?;
    write_u32(out, central_size.min(U32_MAX) as u32)?;
    write_u32(out, central_offset.min(U32_MAX) as u32)?;
    write_u16(out, 0) // No archive comment.
}

/// CRC-32 as zip defines it (IEEE 802.3, reflected, initial and final xor).
fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for byte in bytes {
        crc ^= *byte as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

/// An archive opened for reading, with its central directory parsed.
pub struct Archive {
    file: File,
    path: PathBuf,
    entries: BTreeMap<String, ArchiveEntry>,
}

struct ArchiveEntry {
    crc32: u32,
    size: u64,
    local_header_offset: u64,
}

impl Archive {
    /// Parse `path`'s central directory.
    pub fn open(path: &Path) -> Result<Archive, String> {
        let mut file =
            File::open(path).map_err(|e| format!("Failed to open {}: {}", path.display(), e))?;
        let len = file
            .metadata()
            .map_err(|e| format!("Failed to stat {}: {}", path.display(), e))?
            .len();

        let (central_offset, central_size) = read_directory_location(&mut file, len, path)?;
        let mut directory = vec![0u8; central_size as usize];
        let failed = |e: std::io::Error| {
            format!(
                "Failed to read the central directory of {}: {}",
                path.display(),
                e
            )
        };
        file.seek(SeekFrom::Start(central_offset)).map_err(failed)?;
        file.read_exact(&mut directory).map_err(failed)?;

        Ok(Archive {
            file,
            path: path.to_path_buf(),
            entries: parse_central_directory(&directory, path)?,
        })
    }

    /// The bytes of one entry, or `None` when the archive has no such name.
    pub fn read(&mut self, name: &str) -> Result<Option<Vec<u8>>, String> {
        let Some(entry) = self.entries.get(name) else {
            return Ok(None);
        };
        let (crc, size, offset) = (entry.crc32, entry.size, entry.local_header_offset);
        let path = self.path.clone();
        let failed = |reason: String| {
            format!(
                "Failed to read {} from {}: {}",
                name,
                path.display(),
                reason
            )
        };

        // The local header repeats the name and may carry an extra field the
        // central directory does not, so its length is read rather than
        // assumed.
        let mut header = [0u8; 30];
        self.file
            .seek(SeekFrom::Start(offset))
            .map_err(|e| failed(e.to_string()))?;
        self.file
            .read_exact(&mut header)
            .map_err(|e| failed(e.to_string()))?;
        if u32_at(&header, 0) != LOCAL_HEADER_SIGNATURE {
            return Err(failed("no local header at the recorded offset".to_string()));
        }
        if u16_at(&header, 8) != 0 {
            return Err(failed("the entry is compressed".to_string()));
        }
        let variable = u16_at(&header, 26) as u64 + u16_at(&header, 28) as u64;

        let mut content = vec![0u8; size as usize];
        self.file
            .seek(SeekFrom::Start(offset + 30 + variable))
            .map_err(|e| failed(e.to_string()))?;
        self.file
            .read_exact(&mut content)
            .map_err(|e| failed(e.to_string()))?;
        if crc32(&content) != crc {
            return Err(failed("checksum mismatch".to_string()));
        }
        Ok(Some(content))
    }

    /// One entry as text, or `None` when it is absent.
    pub fn read_to_string(&mut self, name: &str) -> Result<Option<String>, String> {
        let path = self.path.clone();
        match self.read(name)? {
            Some(bytes) => String::from_utf8(bytes).map(Some).map_err(|e| {
                format!(
                    "Failed to read {} from {}: not UTF-8: {}",
                    name,
                    path.display(),
                    e
                )
            }),
            None => Ok(None),
        }
    }
}

/// Find the central directory by scanning back for the end-of-central-directory
/// record.
///
/// The record is 22 bytes plus a comment of up to 64 KiB, so the tail is where
/// it is; nothing this writes has a comment, but an archive that went through
/// another tool might.
fn read_directory_location(file: &mut File, len: u64, path: &Path) -> Result<(u64, u64), String> {
    if len < 22 {
        return Err(format!(
            "{} is too short to be a zip archive",
            path.display()
        ));
    }
    let tail_len = len.min(22 + u16::MAX as u64 + 20);
    let mut tail = vec![0u8; tail_len as usize];
    let failed = |e: std::io::Error| format!("Failed to read the end of {}: {}", path.display(), e);
    file.seek(SeekFrom::Start(len - tail_len)).map_err(failed)?;
    file.read_exact(&mut tail).map_err(failed)?;

    let eocd = (0..=tail.len().saturating_sub(22))
        .rev()
        .find(|start| u32_at(&tail, *start) == EOCD_SIGNATURE)
        .ok_or_else(|| format!("{} is not a zip archive", path.display()))?;

    let central_size = u32_at(&tail, eocd + 12) as u64;
    let central_offset = u32_at(&tail, eocd + 16) as u64;
    if central_size != U32_MAX && central_offset != U32_MAX {
        return Ok((central_offset, central_size));
    }

    // A zip64 archive: the real values are in the record the locator, which
    // sits immediately before the one we just found, points at.
    if eocd < 20 || u32_at(&tail, eocd - 20) != ZIP64_LOCATOR_SIGNATURE {
        return Err(format!("{} has no zip64 locator", path.display()));
    }
    let zip64_offset = u64_at(&tail, eocd - 20 + 8);
    let mut record = [0u8; 56];
    let failed = |e: std::io::Error| {
        format!(
            "Failed to read the zip64 directory of {}: {}",
            path.display(),
            e
        )
    };
    file.seek(SeekFrom::Start(zip64_offset)).map_err(failed)?;
    file.read_exact(&mut record).map_err(failed)?;
    if u32_at(&record, 0) != ZIP64_EOCD_SIGNATURE {
        return Err(format!("{} has no zip64 directory", path.display()));
    }
    Ok((u64_at(&record, 48), u64_at(&record, 40)))
}

fn parse_central_directory(
    directory: &[u8],
    path: &Path,
) -> Result<BTreeMap<String, ArchiveEntry>, String> {
    let mut entries = BTreeMap::new();
    let mut at = 0usize;
    while at + 46 <= directory.len() {
        if u32_at(directory, at) != CENTRAL_HEADER_SIGNATURE {
            break;
        }
        let name_len = u16_at(directory, at + 28) as usize;
        let extra_len = u16_at(directory, at + 30) as usize;
        let comment_len = u16_at(directory, at + 32) as usize;
        let name_at = at + 46;
        let name = directory
            .get(name_at..name_at + name_len)
            .ok_or_else(|| format!("{} has a truncated central directory", path.display()))?;
        let name = String::from_utf8_lossy(name).into_owned();

        entries.insert(
            name,
            ArchiveEntry {
                crc32: u32_at(directory, at + 16),
                size: u32_at(directory, at + 24) as u64,
                local_header_offset: u32_at(directory, at + 42) as u64,
            },
        );
        at = name_at + name_len + extra_len + comment_len;
    }
    Ok(entries)
}

fn u16_at(bytes: &[u8], at: usize) -> u16 {
    let mut value = [0u8; 2];
    value.copy_from_slice(&bytes[at..at + 2]);
    u16::from_le_bytes(value)
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    let mut value = [0u8; 4];
    value.copy_from_slice(&bytes[at..at + 4]);
    u32::from_le_bytes(value)
}

fn u64_at(bytes: &[u8], at: usize) -> u64 {
    let mut value = [0u8; 8];
    value.copy_from_slice(&bytes[at..at + 8]);
    u64::from_le_bytes(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mutants_zip_{}_{}_{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn crc32_matches_the_known_check_value() {
        // The CRC-32 check value every implementation of this polynomial
        // agrees on.
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
        assert_eq!(crc32(b""), 0);
    }

    #[test]
    fn a_tree_survives_a_round_trip() {
        let base = temp_dir("roundtrip");
        let tree = base.join("mutants.out");
        fs::create_dir_all(tree.join("log")).expect("log dir");
        fs::write(tree.join("outcomes.json"), b"{}\n").expect("json");
        // A name with a space, which is what a mutant slug can contain, and a
        // log past any plausible buffer size.
        let big = "x".repeat(100_000);
        fs::write(tree.join("log").join("0000 replace a.log"), &big).expect("log");
        fs::write(tree.join("empty.txt"), b"").expect("empty");

        let archive = base.join("mutants.out.zip");
        write_dir(&tree, "mutants.out", &archive).expect("write");

        let mut read = Archive::open(&archive).expect("open");
        assert_eq!(
            read.read_to_string("mutants.out/outcomes.json")
                .expect("read"),
            Some("{}\n".to_string())
        );
        assert_eq!(
            read.read_to_string("mutants.out/log/0000 replace a.log")
                .expect("read"),
            Some(big)
        );
        assert_eq!(
            read.read_to_string("mutants.out/empty.txt").expect("read"),
            Some(String::new())
        );
        // Names are rooted at the prefix, so the bare name is not an entry.
        assert_eq!(read.read("mutants.out/nothing").expect("read"), None);
        assert_eq!(read.read("outcomes.json").expect("read"), None);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn entries_are_written_in_a_stable_order() {
        let base = temp_dir("order");
        let tree = base.join("mutants.out");
        fs::create_dir_all(tree.join("diff")).expect("diff dir");
        for name in ["b.txt", "a.txt"] {
            fs::write(tree.join(name), name).expect("write");
        }
        fs::write(tree.join("diff").join("0000.diff"), "d").expect("write");

        let first = base.join("first.zip");
        let second = base.join("second.zip");
        write_dir(&tree, "mutants.out", &first).expect("write");
        write_dir(&tree, "mutants.out", &second).expect("write");
        assert_eq!(
            fs::read(&first).expect("first"),
            fs::read(&second).expect("second")
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn an_archive_of_nothing_is_still_a_readable_archive() {
        let base = temp_dir("empty");
        let tree = base.join("mutants.out");
        fs::create_dir_all(&tree).expect("tree");
        let archive = base.join("mutants.out.zip");
        write_dir(&tree, "mutants.out", &archive).expect("write");

        let mut read = Archive::open(&archive).expect("open");
        assert_eq!(read.read("mutants.out/anything").expect("read"), None);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn a_file_that_is_not_a_zip_is_rejected() {
        let base = temp_dir("garbage");
        let path = base.join("not.zip");
        fs::write(&path, b"this is not a zip archive at all").expect("write");
        assert!(Archive::open(&path).is_err());
        let _ = fs::remove_dir_all(&base);
    }
}
