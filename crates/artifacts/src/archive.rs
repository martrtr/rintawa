//! Safe RTW ZIP validation and bounded reads.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::File,
    io::{Cursor, Read, Seek, Write},
    path::Path,
    sync::{Arc, Weak},
};

use zip::{CompressionMethod, ZipArchive};

use crate::{
    ArtifactPath, RTW_MANIFEST_PATH, RtwError, RtwManifest, RtwResult,
    path::{parent_paths, validate_archive_name},
};

/// Default physical and expanded storage policies, not ZIP format limits.
pub const MAX_RTW_ARCHIVE_BYTES: u64 = 4 * 1024 * 1024 * 1024 * 1024;
pub const MAX_RTW_EXPANDED_BYTES: u64 = 8 * 1024 * 1024 * 1024 * 1024;
/// Preserve the former bound for APIs returning a complete in-memory entry.
pub const MAX_BUFFERED_ENTRY_BYTES: u64 = 512 * 1024 * 1024;

/// Host policy limits applied while opening an RTW artifact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RtwLimits {
    /// Maximum physical ZIP size in bytes.
    pub max_archive_bytes: u64,
    /// Maximum number of ZIP entries.
    pub max_entries: usize,
    /// Maximum uncompressed size of one regular file.
    pub max_entry_bytes: u64,
    /// Maximum sum of declared uncompressed entry sizes.
    pub max_uncompressed_bytes: u64,
    /// Maximum uncompressed size of root `rtw.toml`.
    pub max_manifest_bytes: u64,
}

impl Default for RtwLimits {
    fn default() -> Self {
        Self {
            max_archive_bytes: MAX_RTW_ARCHIVE_BYTES,
            max_entries: 100_000,
            max_entry_bytes: MAX_RTW_ARCHIVE_BYTES,
            max_uncompressed_bytes: MAX_RTW_EXPANDED_BYTES,
            max_manifest_bytes: 64 * 1024,
        }
    }
}
/// Metadata for one regular file inside an RTW artifact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactEntry {
    /// Canonical path inside the artifact.
    pub path: ArtifactPath,
    /// Compressed size recorded by the ZIP central directory.
    pub compressed_size: u64,
    /// Uncompressed size recorded by the ZIP central directory.
    pub uncompressed_size: u64,
}

/// A validated RTW ZIP archive backed by a file.
pub struct RtwArchive {
    source_file: Arc<File>,
    archive: ZipArchive<File>,
    manifest: RtwManifest,
    entries: BTreeMap<ArtifactPath, ArtifactEntry>,
    entry_indices: HashMap<ArtifactPath, usize>,
    limits: RtwLimits,
}

impl RtwArchive {
    /// Opens and fully validates RTW container metadata without extracting it.
    ///
    /// # Errors
    ///
    /// Returns an error for malformed ZIP data, unsafe paths, unsupported ZIP
    /// features, host-limit violations, an invalid `rtw.toml`, or a missing
    /// handler entry declared by the manifest.
    pub fn open(path: impl AsRef<Path>, limits: RtwLimits) -> RtwResult<Self> {
        let path = path.as_ref();
        let file = File::open(path)?;
        Self::from_file(file, limits)
    }

    pub(crate) fn from_file(file: File, limits: RtwLimits) -> RtwResult<Self> {
        let archive_bytes = file.metadata()?.len();
        let source_file = Arc::new(file.try_clone()?);
        let validated = validate_reader(file, archive_bytes, limits)?;
        Ok(Self {
            source_file,
            archive: validated.archive,
            manifest: validated.manifest,
            entries: validated.entries,
            entry_indices: validated.entry_indices,
            limits,
        })
    }
    /// Returns the validated root RTW manifest.
    pub fn manifest(&self) -> &RtwManifest {
        &self.manifest
    }
    /// Creates a separately validated view of the same already-open artifact file.
    ///
    /// Validation is repeated so callers never receive a read view based on stale or
    /// partially trusted archive metadata. The cloned OS file handle may share its seek
    /// position with the original handle, so original and forked views must be used
    /// serially rather than read concurrently. This preserves exact-file identity
    /// without reopening a mutable filesystem path.
    ///
    /// # Errors
    ///
    /// Returns an I/O or RTW validation error if the underlying file cannot be cloned
    /// or no longer satisfies the original archive policy.
    pub fn fork(&self) -> RtwResult<Self> {
        Self::from_file(self.source_file.try_clone()?, self.limits)
    }

    /// Returns metadata for regular files in canonical path order.
    pub fn entries(&self) -> impl Iterator<Item = &ArtifactEntry> {
        self.entries.values()
    }

    /// Returns the total ZIP record count, including explicit directory entries.
    pub fn entry_count(&self) -> usize {
        self.archive.len()
    }

    /// Returns whether a regular file exists at the given artifact path.
    pub fn contains(&self, path: &ArtifactPath) -> bool {
        self.entries.contains_key(path)
    }

    /// Reads one regular file within the buffered-read and configured entry limits.
    ///
    /// # Errors
    ///
    /// Returns [`RtwError::EntryNotFound`] for an unknown path, or another RTW
    /// error if decompression or bounded reading fails.
    pub fn read(&mut self, path: &ArtifactPath) -> RtwResult<Vec<u8>> {
        self.read_with_limit(path, MAX_BUFFERED_ENTRY_BYTES)
    }

    /// Reads one regular file with an additional caller-provided byte limit.
    ///
    /// The effective limit never exceeds the archive policy or the buffered-read
    /// ceiling. Use copy_to for larger entries. Declared size is checked before allocating or
    /// decompressing the entry.
    ///
    /// # Errors
    ///
    /// Returns [`RtwError::EntryNotFound`] for an unknown path,
    /// [`RtwError::EntryTooLarge`] when the entry exceeds the effective limit,
    /// or another RTW error if bounded decompression fails.
    pub fn read_with_limit(
        &mut self,
        path: &ArtifactPath,
        maximum_bytes: u64,
    ) -> RtwResult<Vec<u8>> {
        let index = self
            .entry_indices
            .get(path)
            .copied()
            .ok_or_else(|| RtwError::EntryNotFound(path.to_string()))?;
        let entry = self
            .entries
            .get(path)
            .ok_or_else(|| RtwError::EntryNotFound(path.to_string()))?;
        read_zip_entry(
            &mut self.archive,
            index,
            path.as_str(),
            entry.uncompressed_size,
            maximum_bytes
                .min(self.limits.max_entry_bytes)
                .min(MAX_BUFFERED_ENTRY_BYTES),
        )
    }

    /// Opens an independent sequential reader for a validated regular entry.
    /// The archive must outlive its readers. Dropping it revokes all outstanding reads.
    /// Size and CRC are checked before returning the last chunk.
    ///
    /// # Errors
    /// Returns an error for a missing path, invalid ZIP record or corrupt empty file.
    pub fn open_entry(&mut self, path: &ArtifactPath) -> RtwResult<RtwEntryReader> {
        let index = self
            .entry_indices
            .get(path)
            .ok_or_else(|| RtwError::EntryNotFound(path.to_string()))?;
        let file = self.archive.by_index(*index)?;
        let offset = file
            .data_start()
            .ok_or_else(|| std::io::Error::other("missing entry offset"))?;
        let input = EntryInput {
            file: Arc::downgrade(&self.source_file),
            offset,
        }
        .take(file.compressed_size());
        let stream: Box<dyn Read + Send> = match file.compression() {
            CompressionMethod::Stored => Box::new(input),
            CompressionMethod::Deflated => Box::new(flate2::read::DeflateDecoder::new(input)),
            _ => return Err(RtwError::UnsupportedCompression(path.to_string())),
        };
        let mut reader = RtwEntryReader {
            file: Arc::downgrade(&self.source_file),
            stream: flate2::CrcReader::new(stream),
            crc: file.crc32(),
            remaining: file.size(),
        };
        if reader.remaining == 0 {
            reader.finish()?;
        }
        Ok(reader)
    }

    /// Streams one regular entry to a caller-owned writer within existing limits.
    ///
    /// A failure may leave partial bytes in the writer; the caller must discard
    /// them. Declared limits are checked before the first write, and decompression,
    /// size/CRC and writer errors are propagated without publishing output.
    ///
    /// # Errors
    /// Returns an unknown entry, size-limit, corrupt ZIP or writer error.
    pub fn copy_to(
        &mut self,
        path: &ArtifactPath,
        writer: &mut impl Write,
        maximum_bytes: u64,
    ) -> RtwResult<u64> {
        let index = self
            .entry_indices
            .get(path)
            .copied()
            .ok_or_else(|| RtwError::EntryNotFound(path.to_string()))?;
        let entry = self
            .entries
            .get(path)
            .ok_or_else(|| RtwError::EntryNotFound(path.to_string()))?;
        copy_zip_entry(
            &mut self.archive,
            index,
            path.as_str(),
            entry.uncompressed_size,
            maximum_bytes.min(self.limits.max_entry_bytes),
            writer,
        )
    }
}

// Cloned file handles share a cursor. Use independent offsets for interleaved
// readers, including readers owned by different components of the same RTW.
struct EntryInput {
    file: Weak<File>,
    offset: u64,
}

impl Read for EntryInput {
    fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        let file = self
            .file
            .upgrade()
            .ok_or_else(|| std::io::Error::other("archive closed"))?;
        #[cfg(unix)]
        let n = std::os::unix::fs::FileExt::read_at(&*file, bytes, self.offset)?;
        #[cfg(windows)]
        let n = std::os::windows::fs::FileExt::seek_read(&*file, bytes, self.offset)?;
        #[cfg(not(any(unix, windows)))]
        let n = {
            let mut handle = &*file;
            handle.seek(std::io::SeekFrom::Start(self.offset))?;
            handle.read(bytes)?
        };
        self.offset += n as u64;
        Ok(n)
    }
}

/// An RTW entry streamed from its exact open archive without extracting it.
pub struct RtwEntryReader {
    file: Weak<File>,
    stream: flate2::CrcReader<Box<dyn Read + Send>>,
    crc: u32,
    remaining: u64,
}

impl RtwEntryReader {
    /// Declared uncompressed bytes not yet read.
    pub fn remaining(&self) -> u64 {
        self.remaining
    }

    fn finish(&mut self) -> std::io::Result<()> {
        if self.stream.read(&mut [0])? != 0 || self.stream.crc().sum() != self.crc {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "RTW entry size or CRC mismatch",
            ));
        }
        Ok(())
    }
}

impl Read for RtwEntryReader {
    fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        let _lease = self
            .file
            .upgrade()
            .ok_or_else(|| std::io::Error::other("archive closed"))?;
        let len = self.remaining.min(bytes.len() as u64) as usize;
        if len == 0 {
            return Ok(0);
        }
        let n = self.stream.read(&mut bytes[..len])?;
        if n == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        self.remaining -= n as u64;
        if self.remaining == 0 {
            self.finish()?;
        }
        Ok(n)
    }
}

struct ValidatedArchive<R> {
    archive: ZipArchive<R>,
    manifest: RtwManifest,
    entries: BTreeMap<ArtifactPath, ArtifactEntry>,
    entry_indices: HashMap<ArtifactPath, usize>,
}

pub(crate) fn validate_bytes(bytes: &[u8], limits: RtwLimits) -> RtwResult<()> {
    let archive_bytes = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    let _validated = validate_reader(Cursor::new(bytes), archive_bytes, limits)?;
    Ok(())
}

fn validate_reader<R: Read + Seek>(
    reader: R,
    archive_bytes: u64,
    limits: RtwLimits,
) -> RtwResult<ValidatedArchive<R>> {
    if archive_bytes > limits.max_archive_bytes {
        return Err(RtwError::ArchiveTooLarge {
            actual: archive_bytes,
            maximum: limits.max_archive_bytes,
        });
    }
    let mut archive = ZipArchive::new(reader)?;
    let (entries, entry_indices) = validate_entries(&mut archive, limits)?;
    let manifest = read_manifest(&mut archive, &entry_indices, limits)?;
    manifest.validate()?;
    if !entries.contains_key(&manifest.entry) {
        return Err(RtwError::MissingContentEntry(manifest.entry.to_string()));
    }
    Ok(ValidatedArchive {
        archive,
        manifest,
        entries,
        entry_indices,
    })
}

fn validate_entries<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    limits: RtwLimits,
) -> RtwResult<(
    BTreeMap<ArtifactPath, ArtifactEntry>,
    HashMap<ArtifactPath, usize>,
)> {
    if archive.len() > limits.max_entries {
        return Err(RtwError::TooManyEntries {
            actual: archive.len(),
            maximum: limits.max_entries,
        });
    }

    let mut files = HashSet::new();
    let mut directories = HashSet::new();
    let mut entries = BTreeMap::new();
    let mut entry_indices = HashMap::new();
    let mut total_uncompressed = 0_u64;

    for index in 0..archive.len() {
        let file = archive.by_index(index)?;
        let raw_name = std::str::from_utf8(file.name_raw()).map_err(|_| RtwError::InvalidPath {
            path: String::from("<non-utf8>"),
            reason: "ZIP entry names must be UTF-8",
        })?;
        if raw_name != file.name() {
            return Err(RtwError::InvalidPath {
                path: file.name().to_string(),
                reason: "ZIP entry name must use canonical UTF-8 encoding",
            });
        }
        let is_directory = file.is_dir();
        let normalized = validate_archive_name(raw_name, is_directory)?;
        validate_zip_entry_type(&file, &normalized, is_directory)?;
        validate_compression(&file, &normalized)?;
        if file.encrypted() {
            return Err(RtwError::EncryptedEntry(normalized));
        }

        total_uncompressed = total_uncompressed.saturating_add(file.size());
        if total_uncompressed > limits.max_uncompressed_bytes {
            return Err(RtwError::UncompressedArchiveTooLarge {
                actual: total_uncompressed,
                maximum: limits.max_uncompressed_bytes,
            });
        }

        if is_directory {
            if files.contains(&normalized) {
                return Err(RtwError::PathConflict(normalized));
            }
            if !directories.insert(normalized.clone()) {
                return Err(RtwError::DuplicateEntry(normalized));
            }
            continue;
        }

        if file.size() > limits.max_entry_bytes {
            return Err(RtwError::EntryTooLarge {
                path: normalized,
                actual: file.size(),
                maximum: limits.max_entry_bytes,
            });
        }
        if directories.contains(&normalized) {
            return Err(RtwError::PathConflict(normalized));
        }
        if !files.insert(normalized.clone()) {
            return Err(RtwError::DuplicateEntry(normalized));
        }

        let path = ArtifactPath::parse(normalized)?;
        entry_indices.insert(path.clone(), index);
        entries.insert(
            path.clone(),
            ArtifactEntry {
                path,
                compressed_size: file.compressed_size(),
                uncompressed_size: file.size(),
            },
        );
    }
    for path in files.iter().chain(directories.iter()) {
        if let Some(parent) = parent_paths(path).find(|parent| files.contains(*parent)) {
            return Err(RtwError::PathConflict(parent.to_string()));
        }
    }

    if !files.contains(RTW_MANIFEST_PATH) {
        return Err(RtwError::MissingManifest);
    }

    Ok((entries, entry_indices))
}

fn validate_compression<R: Read + Seek>(
    file: &zip::read::ZipFile<'_, R>,
    path: &str,
) -> RtwResult<()> {
    match file.compression() {
        CompressionMethod::Stored | CompressionMethod::Deflated => Ok(()),
        _ => Err(RtwError::UnsupportedCompression(path.to_string())),
    }
}

fn validate_zip_entry_type<R: Read + Seek>(
    file: &zip::read::ZipFile<'_, R>,
    path: &str,
    is_directory: bool,
) -> RtwResult<()> {
    if file.is_symlink() {
        return Err(RtwError::UnsupportedEntryType(path.to_string()));
    }
    let Some(mode) = file.unix_mode() else {
        return Ok(());
    };
    let file_type = mode & 0o170000;
    let expected = if is_directory { 0o040000 } else { 0o100000 };
    if file_type != 0 && file_type != expected {
        return Err(RtwError::UnsupportedEntryType(path.to_string()));
    }
    Ok(())
}
fn read_manifest<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    entry_indices: &HashMap<ArtifactPath, usize>,
    limits: RtwLimits,
) -> RtwResult<RtwManifest> {
    let manifest_path = ArtifactPath::parse(RTW_MANIFEST_PATH)?;
    let index = entry_indices
        .get(&manifest_path)
        .copied()
        .ok_or(RtwError::MissingManifest)?;
    let declared_size = archive.by_index(index)?.size();
    if declared_size > limits.max_manifest_bytes {
        return Err(RtwError::ManifestTooLarge {
            actual: declared_size,
            maximum: limits.max_manifest_bytes,
        });
    }
    let bytes = read_zip_entry(
        archive,
        index,
        RTW_MANIFEST_PATH,
        declared_size,
        limits.max_manifest_bytes,
    )?;
    let source = std::str::from_utf8(&bytes).map_err(|_| RtwError::InvalidManifestEncoding)?;
    let manifest: RtwManifest = toml::from_str(source)?;
    Ok(manifest)
}

fn read_zip_entry<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    index: usize,
    path: &str,
    declared_size: u64,
    maximum: u64,
) -> RtwResult<Vec<u8>> {
    let mut output = Vec::new();
    copy_zip_entry(archive, index, path, declared_size, maximum, &mut output)?;
    Ok(output)
}

fn copy_zip_entry<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    index: usize,
    path: &str,
    declared_size: u64,
    maximum: u64,
    writer: &mut impl Write,
) -> RtwResult<u64> {
    if declared_size > maximum {
        return Err(RtwError::EntryTooLarge {
            path: path.to_string(),
            actual: declared_size,
            maximum,
        });
    }
    let mut file = archive.by_index(index)?;
    let mut total = 0_u64;
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        total = total.saturating_add(read as u64);
        if total > maximum.min(declared_size) {
            return Err(RtwError::EntryTooLarge {
                path: path.to_string(),
                actual: total,
                maximum: maximum.min(declared_size),
            });
        }
        writer.write_all(&buffer[..read])?;
    }
    if total != declared_size {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "ZIP entry size differs from declared size",
        )
        .into());
    }
    Ok(total)
}
