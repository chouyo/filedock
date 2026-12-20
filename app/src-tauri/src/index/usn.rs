//! Unprivileged Windows USN journal reading.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind};
use std::os::windows::ffi::OsStringExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::{Path, PathBuf};
use std::ptr;
use std::time::{Duration, Instant};

use rusqlite::OptionalExtension;
use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::Storage::FileSystem::{
    ExtendedFileIdType, FileIdType, GetFileInformationByHandle, GetFinalPathNameByHandleW,
    GetVolumeInformationByHandleW, OpenFileById, BY_HANDLE_FILE_INFORMATION,
    FILE_ATTRIBUTE_DIRECTORY, FILE_FLAG_BACKUP_SEMANTICS, FILE_ID_128, FILE_ID_DESCRIPTOR,
    FILE_ID_DESCRIPTOR_0, FILE_READ_ATTRIBUTES, VOLUME_NAME_GUID,
};
use windows_sys::Win32::System::Ioctl::{
    FSCTL_QUERY_USN_JOURNAL, FSCTL_READ_UNPRIVILEGED_USN_JOURNAL, USN_REASON_FILE_DELETE,
    USN_REASON_HARD_LINK_CHANGE,
};
use windows_sys::Win32::System::IO::DeviceIoControl;

use super::usn_filter::Filter;
use super::{Change, Index, Level, Root};

const BUFFER_SIZE: usize = 64 * 1024;
const MAX_RECORDS: usize = 200_000;
const TIMEOUT: Duration = Duration::from_secs(60);
const IDENTIFIER_PREFIX: &str = "usn3:";

#[derive(Clone, Copy, Debug)]
pub(super) struct Snapshot {
    volume_id: [u8; 36],
    root_id: u64,
    journal_id: u64,
    first: i64,
    next: i64,
    lowest_valid: i64,
}

#[derive(Debug, PartialEq, Eq)]
struct Record {
    file_id: FileId,
    parent_id: FileId,
    usn: i64,
    reason: u32,
    attributes: u32,
    #[cfg(test)]
    name: OsString,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum FileId {
    V2(u64),
    V3(u128),
}

pub(super) struct Journal {
    directory: File,
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, message)
}

fn require_ntfs(filesystem: &[u16]) -> io::Result<()> {
    let end = filesystem
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(filesystem.len());
    if String::from_utf16_lossy(&filesystem[..end]).eq_ignore_ascii_case("NTFS") {
        Ok(())
    } else {
        Err(io::Error::new(
            ErrorKind::Unsupported,
            "USN replay requires NTFS",
        ))
    }
}

impl Journal {
    #[cfg(feature = "experimental-usn")]
    pub(super) fn owns_checkpoint(identifier: &str) -> bool {
        identifier.starts_with(IDENTIFIER_PREFIX)
    }

    pub(super) fn checkpoint(root: &Root) -> io::Result<Snapshot> {
        let snapshot = Self::open(&root.path)?.snapshot()?;
        if snapshot.next < 0 {
            return Err(invalid("invalid negative USN checkpoint"));
        }
        Ok(snapshot)
    }

    pub(super) fn save_initial_checkpoint(
        index: &Index,
        root: &Root,
        snapshot: Snapshot,
    ) -> super::IResult<()> {
        let _guard = super::lock(&index.usn_lock);
        if !index.roots().0.contains(root) {
            return Err(invalid("USN root is no longer configured").into());
        }
        Self::reconcile_full(index, root)?;
        let filter = Filter::build(index, root, &snapshot.volume_id)?;
        let current = Self::checkpoint(root)?;
        validate_range(snapshot, current, current.next)?;
        Self::save_checkpoint(index, root, snapshot, &filter)
    }

    fn prepare_filters(index: &Index) -> super::IResult<()> {
        super::lock(&index.writer).execute_batch(
            "CREATE TABLE IF NOT EXISTS usn_filters (
                 path TEXT NOT NULL, recursive INTEGER NOT NULL,
                 journal_id TEXT NOT NULL, checkpoint INTEGER NOT NULL,
                 data BLOB NOT NULL, PRIMARY KEY(path, recursive)
             )",
        )?;
        super::lock(&index.writer).execute(
            "DELETE FROM usn_filters WHERE NOT EXISTS (
                 SELECT 1 FROM roots WHERE roots.path = usn_filters.path
                 AND roots.recursive = usn_filters.recursive
             )",
            [],
        )?;
        Ok(())
    }

    fn load_filter(
        index: &Index,
        root: &Root,
        identifier: &str,
        checkpoint: u64,
    ) -> super::IResult<Option<Filter>> {
        let data: Option<Vec<u8>> = super::lock(&index.reader)
            .query_row(
                "SELECT data FROM usn_filters WHERE path = ?1 AND recursive = ?2
                 AND journal_id = ?3 AND checkpoint = ?4",
                rusqlite::params![
                    super::store::path_s(&root.path),
                    root.recursive,
                    identifier,
                    checkpoint as i64
                ],
                |row| row.get(0),
            )
            .optional()?;
        match data {
            Some(data) => match Filter::decode(data) {
                Ok(filter) => Ok(Some(filter)),
                Err(error) => {
                    eprintln!(
                        "index: invalid USN filter for {}: {error}",
                        root.path.display()
                    );
                    Ok(None)
                }
            },
            None => Ok(None),
        }
    }

    fn save_checkpoint(
        index: &Index,
        root: &Root,
        snapshot: Snapshot,
        filter: &Filter,
    ) -> super::IResult<()> {
        Self::prepare_filters(index)?;
        let conn = super::lock(&index.writer);
        let tx = conn.unchecked_transaction()?;
        let errors: i64 = tx.query_row(
            "SELECT walk_errors FROM roots WHERE path = ?1 AND recursive = ?2",
            rusqlite::params![super::store::path_s(&root.path), root.recursive],
            |row| row.get(0),
        )?;
        if errors != 0 {
            return Err(invalid("cannot checkpoint a root with indexing errors").into());
        }
        let identifier = snapshot.identifier();
        tx.execute(
            "UPDATE roots SET journal_id = ?3, checkpoint = ?4 WHERE path = ?1 AND recursive = ?2",
            rusqlite::params![
                super::store::path_s(&root.path),
                root.recursive,
                identifier,
                snapshot.next
            ],
        )?;
        tx.execute(
            "INSERT INTO usn_filters(path, recursive, journal_id, checkpoint, data)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(path, recursive) DO UPDATE SET
                 journal_id = excluded.journal_id, checkpoint = excluded.checkpoint, data = excluded.data",
            rusqlite::params![super::store::path_s(&root.path), root.recursive, identifier, snapshot.next, filter.encode()],
        )?;
        tx.commit()?;
        Ok(())
    }

    fn open(path: &Path) -> io::Result<Self> {
        let directory = OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(7)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)?;
        let mut filesystem = [0u16; 32];
        // SAFETY: the live directory handle and filesystem-name buffer are valid.
        if unsafe {
            GetVolumeInformationByHandleW(
                directory.as_raw_handle() as _,
                ptr::null_mut(),
                0,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                filesystem.as_mut_ptr(),
                filesystem.len() as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        require_ntfs(&filesystem)?;
        Ok(Self { directory })
    }

    /// Directory listings that may have changed, or an error if the records do
    /// not provide enough information to safely avoid a full reconciliation.
    fn affected_directories(
        journal: &Journal,
        root: &Root,
        records: &[Record],
        filter: &mut Filter,
    ) -> io::Result<HashSet<PathBuf>> {
        let canonical_root = std::fs::canonicalize(&root.path)?;
        let mut directories = HashSet::new();
        let mut parents: HashMap<FileId, PathBuf> = HashMap::new();
        let mut children: HashMap<u64, Vec<u64>> = HashMap::new();
        for record in records {
            let FileId::V2(file_id) = record.file_id else {
                return Err(invalid("unsupported USN file ID for membership filter"));
            };
            let FileId::V2(parent_id) = record.parent_id else {
                return Err(invalid("unsupported USN parent ID for membership filter"));
            };
            if record.attributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
                if record.reason & USN_REASON_HARD_LINK_CHANGE != 0 {
                    return Err(invalid("USN directory change requires a full scan"));
                }
                children.entry(parent_id).or_default().push(file_id);
            }
        }
        let mut pending: Vec<u64> = children
            .iter()
            .filter(|(parent, _)| filter.contains(**parent))
            .flat_map(|(_, children)| children.iter().copied())
            .collect();
        let mut visited = HashSet::new();
        while let Some(id) = pending.pop() {
            if visited.insert(id) {
                filter.insert(id);
                if let Some(children) = children.get(&id) {
                    pending.extend(children);
                }
            }
        }
        let mut relevant = HashSet::new();
        for record in records {
            let (FileId::V2(file_id), FileId::V2(parent_id)) = (record.file_id, record.parent_id)
            else {
                unreachable!("file IDs were checked above");
            };
            if filter.contains(parent_id) {
                relevant.insert(file_id);
            }
        }
        for id in relevant {
            filter.insert(id);
        }
        let mut files = HashSet::new();
        let mut unrelated_links = HashSet::new();
        for record in records {
            let FileId::V2(file_id) = record.file_id else {
                unreachable!("file IDs were checked above");
            };
            let FileId::V2(parent_id) = record.parent_id else {
                unreachable!("parent IDs were checked above");
            };
            if record.reason & USN_REASON_HARD_LINK_CHANGE != 0 {
                if filter.contains(file_id) || filter.contains(parent_id) {
                    return Err(invalid("USN hard-link change requires a full scan"));
                }
                if unrelated_links.insert(record.file_id) {
                    let file = journal.open_by_id(record.file_id)?;
                    let mut info = BY_HANDLE_FILE_INFORMATION::default();
                    // SAFETY: the live file handle and output structure are valid.
                    if unsafe { GetFileInformationByHandle(file.as_raw_handle() as _, &mut info) }
                        == 0
                    {
                        return Err(io::Error::last_os_error());
                    }
                    if info.nNumberOfLinks != 1 {
                        return Err(invalid("unrelated USN file has multiple hard links"));
                    }
                    let path = Self::final_path(&file, 0)?;
                    let parent = path
                        .parent()
                        .ok_or_else(|| invalid("USN file has no parent"))?;
                    if parent
                        .strip_prefix(&canonical_root)
                        .ok()
                        .is_some_and(|p| root.recursive || p.as_os_str().is_empty())
                    {
                        return Err(invalid("USN hard link is inside the tracked root"));
                    }
                }
                continue;
            }
            if !filter.contains(file_id) && !filter.contains(parent_id) {
                continue;
            }
            let parent = match parents.get(&record.parent_id) {
                Some(path) => path,
                None => {
                    let path = journal.path_by_id(record.parent_id).map_err(|e| {
                        io::Error::new(
                            e.kind(),
                            format!(
                                "cannot resolve USN parent (reason {:x}, attributes {:x}, zero ID {}): {e}",
                                record.reason,
                                record.attributes,
                                matches!(record.parent_id, FileId::V2(0) | FileId::V3(0))
                            ),
                        )
                    })?;
                    parents.entry(record.parent_id).or_insert(path)
                }
            };
            let relative = parent.strip_prefix(&canonical_root).ok();
            let tracked = relative.is_some_and(|p| root.recursive || p.as_os_str().is_empty());
            if !tracked && filter.contains(parent_id) {
                return Err(invalid("previously tracked USN parent moved"));
            }
            if record.attributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
                if !tracked {
                    return Err(invalid("tracked USN directory moved outside its root"));
                }
                let relative = relative.unwrap();
                directories.insert(if relative.as_os_str().is_empty() {
                    root.path.clone()
                } else {
                    root.path.join(relative)
                });
                continue;
            }
            if tracked {
                if record.reason & USN_REASON_FILE_DELETE != 0 {
                    return Err(invalid("USN deletion requires a full scan"));
                }
            }
            if !files.contains(&record.file_id) {
                let file = match journal.open_by_id(record.file_id) {
                    Ok(file) => file,
                    Err(e) if !tracked && e.kind() == ErrorKind::NotFound => continue,
                    Err(e) => {
                        return Err(io::Error::new(
                            e.kind(),
                            format!(
                                "cannot resolve USN file (reason {:x}, attributes {:x}, tracked {}): {e}",
                                record.reason, record.attributes, tracked
                            ),
                        ));
                    }
                };
                let mut info = BY_HANDLE_FILE_INFORMATION::default();
                // SAFETY: `file` owns a valid handle and `info` is writable.
                if unsafe { GetFileInformationByHandle(file.as_raw_handle() as _, &mut info) } == 0
                {
                    return Err(io::Error::last_os_error());
                }
                if info.nNumberOfLinks != 1 {
                    return Err(invalid("USN file has multiple hard links"));
                }
                files.insert(record.file_id);
            }
            let current = if tracked {
                parent.clone()
            } else {
                let path = journal.path_by_id(record.file_id)?;
                match path.parent() {
                    Some(parent) => parent.to_path_buf(),
                    None => return Err(invalid("USN file has no parent")),
                }
            };
            if let Ok(relative) = current.strip_prefix(&canonical_root) {
                if root.recursive || relative.as_os_str().is_empty() {
                    directories.insert(if relative.as_os_str().is_empty() {
                        root.path.clone()
                    } else {
                        root.path.join(relative)
                    });
                }
            }
        }
        Ok(directories)
    }

    fn reconcile_full(index: &Index, root: &Root) -> super::IResult<HashSet<Change>> {
        if index.reconcile_once_locked(root, Level::FullByHandle)? {
            Ok(HashSet::from([Change::Tree(root.path.clone())]))
        } else {
            Ok(HashSet::new())
        }
    }

    fn replay_records(
        index: &Index,
        journal: &Journal,
        root: &Root,
        records: &[Record],
        filter: &mut Filter,
    ) -> super::IResult<HashSet<Change>> {
        let dirs = Self::affected_directories(journal, root, records, filter)?;
        index.apply_paths_locked(&dirs)
    }

    /// Replays one indexed root. Any uncertainty triggers a full reconciliation;
    /// a checkpoint is only advanced after applying the result.
    pub(super) fn catch_up(index: &Index, root: &Root) -> super::IResult<HashSet<Change>> {
        let _guard = super::lock(&index.usn_lock);
        if !index.roots().0.contains(root) {
            return Err(invalid("USN root is no longer configured").into());
        }
        let journal = Journal::open(&root.path)?;
        let end = journal.snapshot()?;
        if end.next < 0 {
            return Err(invalid("invalid negative USN checkpoint").into());
        }
        Self::prepare_filters(index)?;
        let saved = index.checkpoints()?;
        let identifier = end.identifier();
        let previous = saved.get(root).and_then(|(id, position)| {
            (id == &identifier && *position <= i64::MAX as u64).then_some(*position as i64)
        });

        let previous_filter = match previous {
            Some(position) => Self::load_filter(index, root, &identifier, position as u64)?,
            None => None,
        };
        let (changes, filter) = match (previous, previous_filter) {
            (Some(position), Some(mut filter)) => {
                let before = Snapshot {
                    next: position,
                    ..end
                };
                let replay = journal
                    .read(before, end.next)
                    .map_err(|error| -> Box<dyn std::error::Error + Send + Sync> {
                        Box::new(error)
                    })
                    .and_then(|records| {
                        Self::replay_records(index, &journal, root, &records, &mut filter)
                    });
                match replay {
                    Ok(changes) => (changes, filter),
                    Err(error) => {
                        eprintln!(
                            "index: USN replay {} requires full reconciliation: {error}",
                            root.path.display()
                        );
                        let changes = Self::reconcile_full(index, root)?;
                        (changes, Filter::build(index, root, &end.volume_id)?)
                    }
                }
            }
            _ => {
                let changes = Self::reconcile_full(index, root)?;
                (changes, Filter::build(index, root, &end.volume_id)?)
            }
        };
        let current = Self::checkpoint(root)?;
        validate_range(end, current, current.next)?;
        Self::save_checkpoint(index, root, end, &filter)?;
        Ok(changes)
    }

    fn ioctl(&self, code: u32, input: &[u8], output: &mut [u8]) -> io::Result<usize> {
        let mut returned = 0u32;
        // SAFETY: the live directory handle and buffers remain valid for this
        // synchronous call; the kernel reports the initialized output length.
        let ok = unsafe {
            DeviceIoControl(
                self.directory.as_raw_handle() as _,
                code,
                if input.is_empty() {
                    ptr::null()
                } else {
                    input.as_ptr().cast()
                },
                input.len() as u32,
                output.as_mut_ptr().cast(),
                output.len() as u32,
                &mut returned,
                ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        if returned as usize > output.len() {
            return Err(invalid("USN output length exceeds buffer"));
        }
        Ok(returned as usize)
    }

    fn snapshot(&self) -> io::Result<Snapshot> {
        let mut data = [0u8; 56];
        let len = self.ioctl(FSCTL_QUERY_USN_JOURNAL, &[], &mut data)?;
        if len < data.len() {
            return Err(invalid("truncated USN journal information"));
        }
        Ok(Snapshot {
            volume_id: Self::volume_id(&self.directory)?,
            root_id: Self::file_id(&self.directory)?,
            journal_id: u64::from_le_bytes(data[0..8].try_into().unwrap()),
            first: i64::from_le_bytes(data[8..16].try_into().unwrap()),
            next: i64::from_le_bytes(data[16..24].try_into().unwrap()),
            lowest_valid: i64::from_le_bytes(data[24..32].try_into().unwrap()),
        })
    }

    fn path_by_id(&self, id: FileId) -> io::Result<PathBuf> {
        let file = self.open_by_id(id)?;
        Self::final_path(&file, 0)
    }

    fn final_path(file: &File, flags: u32) -> io::Result<PathBuf> {
        let mut buffer = vec![0u16; 512];
        loop {
            // SAFETY: `file` owns a live handle and `buffer` is writable.
            let len = unsafe {
                GetFinalPathNameByHandleW(
                    file.as_raw_handle() as _,
                    buffer.as_mut_ptr(),
                    buffer.len() as u32,
                    flags,
                )
            } as usize;
            if len == 0 {
                return Err(io::Error::last_os_error());
            }
            if len < buffer.len() {
                return Ok(PathBuf::from(OsString::from_wide(&buffer[..len])));
            }
            if len >= 32_768 {
                return Err(invalid("resolved USN path is too long"));
            }
            buffer.resize(len + 1, 0);
        }
    }

    pub(super) fn volume_id(directory: &File) -> io::Result<[u8; 36]> {
        let path = Journal::final_path(directory, VOLUME_NAME_GUID)?;
        let path = path.to_string_lossy();
        let tail = path
            .strip_prefix(r"\\?\Volume{")
            .ok_or_else(|| invalid("USN volume does not have a GUID path"))?;
        let guid = tail
            .get(..36)
            .filter(|_| tail.as_bytes().get(36) == Some(&b'}'))
            .ok_or_else(|| invalid("invalid USN volume GUID"))?;
        if !guid.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        }) {
            return Err(invalid("invalid USN volume GUID"));
        }
        Ok(guid.to_ascii_lowercase().as_bytes().try_into().unwrap())
    }

    pub(super) fn file_id(file: &File) -> io::Result<u64> {
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: the handle is live and the output structure is writable.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle() as _, &mut info) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let id = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
        if id == 0 {
            return Err(invalid("invalid USN root file ID"));
        }
        Ok(id)
    }

    fn open_by_id(&self, id: FileId) -> io::Result<File> {
        let (kind, identifier) = match id {
            FileId::V2(id) => (FileIdType, FILE_ID_DESCRIPTOR_0 { FileId: id as i64 }),
            FileId::V3(id) => (
                ExtendedFileIdType,
                FILE_ID_DESCRIPTOR_0 {
                    ExtendedFileId: FILE_ID_128 {
                        Identifier: id.to_le_bytes(),
                    },
                },
            ),
        };
        let descriptor = FILE_ID_DESCRIPTOR {
            dwSize: std::mem::size_of::<FILE_ID_DESCRIPTOR>() as u32,
            Type: kind,
            Anonymous: identifier,
        };
        // SAFETY: the directory handle and descriptor remain valid, and the
        // returned handle is immediately owned by `File`.
        let raw = unsafe {
            OpenFileById(
                self.directory.as_raw_handle() as _,
                &descriptor,
                FILE_READ_ATTRIBUTES,
                7,
                ptr::null(),
                FILE_FLAG_BACKUP_SEMANTICS,
            )
        };
        if raw == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { File::from_raw_handle(raw as _) })
    }

    fn read(&self, before: Snapshot, end: i64) -> io::Result<Vec<Record>> {
        let current = self.snapshot()?;
        validate_range(before, current, end)?;
        let mut input = [0u8; 40];
        input[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
        input[32..40].copy_from_slice(&before.journal_id.to_le_bytes());
        let mut output = vec![0u8; BUFFER_SIZE];
        let mut records = Vec::new();
        let mut position = before.next;
        let deadline = Instant::now() + TIMEOUT;
        while position < end {
            if Instant::now() >= deadline {
                return Err(io::Error::new(ErrorKind::TimedOut, "USN read timed out"));
            }
            input[0..8].copy_from_slice(&position.to_le_bytes());
            let len = self.ioctl(FSCTL_READ_UNPRIVILEGED_USN_JOURNAL, &input, &mut output)?;
            let (next, batch) = parse_batch(&output[..len])?;
            if next <= position {
                return Err(invalid("USN read did not advance"));
            }
            for record in batch {
                if record.usn < position || record.usn >= next {
                    return Err(invalid("USN record outside returned range"));
                }
                if record.usn < end {
                    if records.len() == MAX_RECORDS {
                        return Err(invalid("USN read exceeded record limit"));
                    }
                    records.push(record);
                }
            }
            position = next;
        }
        validate_range(before, self.snapshot()?, end)?;
        Ok(records)
    }
}

impl Snapshot {
    fn identifier(&self) -> String {
        format!(
            "{}{}:{:016x}:{:016x}",
            IDENTIFIER_PREFIX,
            String::from_utf8_lossy(&self.volume_id),
            self.journal_id,
            self.root_id
        )
    }
}

fn validate_range(before: Snapshot, current: Snapshot, end: i64) -> io::Result<()> {
    if current.volume_id != before.volume_id
        || current.root_id != before.root_id
        || current.journal_id != before.journal_id
        || before.next < current.first.max(current.lowest_valid)
        || before.next > end
        || end > current.next
    {
        return Err(invalid(
            "USN journal changed or checkpoint is outside available history",
        ));
    }
    Ok(())
}

fn parse_batch(data: &[u8]) -> io::Result<(i64, Vec<Record>)> {
    if data.len() < 8 {
        return Err(invalid("truncated USN response"));
    }
    let next = i64::from_le_bytes(data[..8].try_into().unwrap());
    let mut records = Vec::new();
    let mut pos = 8;
    while pos < data.len() {
        if data.len() - pos < 8 {
            return Err(invalid("truncated USN record header"));
        }
        let length = u32::from_le_bytes(data[pos..pos + 4].try_into().unwrap()) as usize;
        if length < 8 || length > data.len() - pos {
            return Err(invalid("invalid USN record length"));
        }
        records.push(parse_record(&data[pos..pos + length])?);
        pos += length;
    }
    Ok((next, records))
}

fn parse_record(data: &[u8]) -> io::Result<Record> {
    let version = u16::from_le_bytes(data[4..6].try_into().unwrap());
    let (minimum, id_len, parent, usn, reason, attributes, name_len, name_offset) = match version {
        2 => (60, 8, 16, 24, 40, 52, 56, 58),
        3 => (76, 16, 24, 40, 56, 68, 72, 74),
        _ => return Err(invalid("unsupported USN record version")),
    };
    if data.len() < minimum {
        return Err(invalid("truncated USN record"));
    }
    let read_id = |offset: usize| {
        if id_len == 8 {
            FileId::V2(u64::from_le_bytes(
                data[offset..offset + 8].try_into().unwrap(),
            ))
        } else {
            FileId::V3(u128::from_le_bytes(
                data[offset..offset + 16].try_into().unwrap(),
            ))
        }
    };
    let size = u16::from_le_bytes(data[name_len..name_len + 2].try_into().unwrap()) as usize;
    let offset =
        u16::from_le_bytes(data[name_offset..name_offset + 2].try_into().unwrap()) as usize;
    if size % 2 != 0 || offset < minimum || offset > data.len() || size > data.len() - offset {
        return Err(invalid("invalid USN file name"));
    }
    #[cfg(test)]
    let name: Vec<u16> = data[offset..offset + size]
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    Ok(Record {
        file_id: read_id(8),
        parent_id: read_id(parent),
        usn: i64::from_le_bytes(data[usn..usn + 8].try_into().unwrap()),
        reason: u32::from_le_bytes(data[reason..reason + 4].try_into().unwrap()),
        attributes: u32::from_le_bytes(data[attributes..attributes + 4].try_into().unwrap()),
        #[cfg(test)]
        name: OsString::from_wide(&name),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_unsupported_filesystems() {
        assert!(require_ntfs(&"NTFS\0".encode_utf16().collect::<Vec<_>>()).is_ok());
        for filesystem in ["ReFS", "FAT32", "exFAT"] {
            let error = require_ntfs(&filesystem.encode_utf16().collect::<Vec<_>>()).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Unsupported);
        }
    }
    use crate::config::{Category, TargetRule};
    use crate::scan::scan_category;
    use std::fs;
    use windows_sys::Win32::System::Ioctl::{
        USN_REASON_FILE_CREATE, USN_REASON_FILE_DELETE, USN_REASON_HARD_LINK_CHANGE,
        USN_REASON_RENAME_NEW_NAME, USN_REASON_RENAME_OLD_NAME,
    };

    fn file_id(file: &File) -> FileId {
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: `file` is open and `info` points to writable storage.
        assert_ne!(
            unsafe { GetFileInformationByHandle(file.as_raw_handle() as _, &mut info) },
            0
        );
        FileId::V2((u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow))
    }

    fn record(version: u16, name: &str) -> Vec<u8> {
        let (minimum, parent, usn, reason, name_len, name_offset) = match version {
            2 => (60, 16, 24, 40, 56, 58),
            3 => (76, 24, 40, 56, 72, 74),
            _ => unreachable!(),
        };
        let encoded: Vec<u16> = name.encode_utf16().collect();
        let mut bytes = vec![0u8; minimum + encoded.len() * 2];
        let len = bytes.len() as u32;
        bytes[..4].copy_from_slice(&len.to_le_bytes());
        bytes[4..6].copy_from_slice(&version.to_le_bytes());
        bytes[8..16].copy_from_slice(&123u64.to_le_bytes());
        bytes[parent..parent + 8].copy_from_slice(&456u64.to_le_bytes());
        bytes[usn..usn + 8].copy_from_slice(&100i64.to_le_bytes());
        bytes[reason..reason + 4].copy_from_slice(&42u32.to_le_bytes());
        bytes[name_len..name_len + 2].copy_from_slice(&((encoded.len() * 2) as u16).to_le_bytes());
        bytes[name_offset..name_offset + 2].copy_from_slice(&(minimum as u16).to_le_bytes());
        for (i, c) in encoded.iter().enumerate() {
            bytes[minimum + i * 2..minimum + i * 2 + 2].copy_from_slice(&c.to_le_bytes());
        }
        bytes
    }

    #[test]
    fn parses_v2_and_v3_including_redacted_names() {
        for (version, name) in [(2, ""), (3, "测试.txt")] {
            let mut item = record(version, name);
            if version == 3 {
                item[16..24].copy_from_slice(&1u64.to_le_bytes());
            }
            let mut batch = 101i64.to_le_bytes().to_vec();
            batch.extend(item);
            let (next, parsed) = parse_batch(&batch).unwrap();
            assert_eq!(next, 101);
            assert_eq!(
                parsed,
                vec![Record {
                    file_id: if version == 3 {
                        FileId::V3(123 + (1u128 << 64))
                    } else {
                        FileId::V2(123)
                    },
                    parent_id: if version == 3 {
                        FileId::V3(456)
                    } else {
                        FileId::V2(456)
                    },
                    usn: 100,
                    reason: 42,
                    attributes: 0,
                    name: OsString::from(name),
                }]
            );
        }
    }

    #[test]
    fn rejects_truncated_unknown_and_invalid_records() {
        assert!(parse_batch(&[0; 7]).is_err());
        let mut item = record(2, "a");
        item[4..6].copy_from_slice(&4u16.to_le_bytes());
        let mut batch = 101i64.to_le_bytes().to_vec();
        batch.extend(&item);
        assert!(parse_batch(&batch).is_err());
        item[4..6].copy_from_slice(&2u16.to_le_bytes());
        item[56..58].copy_from_slice(&3u16.to_le_bytes());
        batch.truncate(8);
        batch.extend(&item);
        assert!(parse_batch(&batch).is_err());
        item[56..58].copy_from_slice(&2u16.to_le_bytes());
        item[58..60].copy_from_slice(&61u16.to_le_bytes());
        batch.truncate(8);
        batch.extend(&item);
        assert!(parse_batch(&batch).is_err());
        batch.pop();
        assert!(parse_batch(&batch).is_err());
    }

    #[test]
    fn rejects_expired_or_replaced_journal() {
        let before = Snapshot {
            volume_id: *b"12345678-1234-1234-1234-123456789abc",
            root_id: 123,
            journal_id: 1,
            first: 1,
            next: 10,
            lowest_valid: 1,
        };
        let current = Snapshot {
            volume_id: before.volume_id,
            root_id: before.root_id,
            journal_id: 1,
            first: 5,
            next: 20,
            lowest_valid: 1,
        };
        assert!(validate_range(before, current, 20).is_ok());
        let other_volume = Snapshot {
            volume_id: *b"abcdefab-1234-1234-1234-123456789abc",
            ..current
        };
        assert_ne!(before.identifier(), other_volume.identifier());
        assert!(validate_range(before, other_volume, 20).is_err());
        let other_root = Snapshot {
            root_id: 456,
            ..current
        };
        assert_ne!(before.identifier(), other_root.identifier());
        assert!(validate_range(before, other_root, 20).is_err());
        assert!(validate_range(
            before,
            Snapshot {
                first: 11,
                ..current
            },
            20
        )
        .is_err());
        assert!(validate_range(
            before,
            Snapshot {
                lowest_valid: 11,
                ..current
            },
            20
        )
        .is_err());
        assert!(validate_range(
            before,
            Snapshot {
                journal_id: 2,
                ..current
            },
            20
        )
        .is_err());
        assert!(validate_range(before, current, 21).is_err());
        assert!(validate_range(before, current, 9).is_err());
    }

    #[test]
    #[ignore = "requires an accessible NTFS volume with an active USN journal"]
    fn reads_real_create_modify_rename_and_delete() {
        let tmp = tempfile::tempdir().unwrap();
        let journal = Journal::open(tmp.path()).unwrap();
        let before = journal.snapshot().unwrap();
        let path = tmp.path().join("original.txt");
        let renamed = tmp.path().join("renamed.txt");
        fs::write(&path, "original").unwrap();
        let file = File::open(&path).unwrap();
        let id = file_id(&file);
        drop(file);
        assert_eq!(
            journal.path_by_id(id).unwrap(),
            fs::canonicalize(&path).unwrap()
        );
        fs::write(&path, "modified").unwrap();
        fs::rename(&path, &renamed).unwrap();
        fs::remove_file(&renamed).unwrap();
        let end = journal.snapshot().unwrap();
        let records = journal.read(before, end.next).unwrap();
        let reasons = records
            .iter()
            .filter(|record| record.file_id == id)
            .fold(0, |all, record| all | record.reason);
        let expected = USN_REASON_FILE_CREATE
            | USN_REASON_FILE_DELETE
            | USN_REASON_RENAME_OLD_NAME
            | USN_REASON_RENAME_NEW_NAME;
        assert_eq!(reasons & expected, expected);
        assert_ne!(reasons & 7, 0);
        let parent = records
            .iter()
            .find(|record| record.file_id == id)
            .unwrap()
            .parent_id;
        assert_eq!(
            journal.path_by_id(parent).unwrap(),
            fs::canonicalize(tmp.path()).unwrap()
        );
        assert!(
            journal.path_by_id(id).is_err(),
            "deleted file cannot be opened"
        );
    }

    #[test]
    #[ignore = "requires an accessible NTFS volume with an active USN journal"]
    fn reads_cross_directory_rename_and_hard_link() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("source");
        let destination = tmp.path().join("destination");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&destination).unwrap();
        let original = source.join("original.txt");
        let linked = destination.join("link.txt");
        let renamed = destination.join("renamed.txt");
        fs::write(&original, "original").unwrap();
        let id = file_id(&File::open(&original).unwrap());
        let source_id = file_id(&Journal::open(&source).unwrap().directory);
        let destination_id = file_id(&Journal::open(&destination).unwrap().directory);
        let journal = Journal::open(tmp.path()).unwrap();
        let before = journal.snapshot().unwrap();

        fs::hard_link(&original, &linked).unwrap();
        fs::write(&linked, "changed through hard link").unwrap();
        fs::rename(&original, &renamed).unwrap();
        fs::remove_file(&renamed).unwrap();
        let end = journal.snapshot().unwrap();
        let records = journal.read(before, end.next).unwrap();
        let records: Vec<_> = records
            .iter()
            .filter(|record| record.file_id == id)
            .collect();
        assert!(records
            .iter()
            .any(|r| r.reason & USN_REASON_HARD_LINK_CHANGE != 0));
        assert!(records
            .iter()
            .any(|r| r.reason & USN_REASON_RENAME_OLD_NAME != 0 && r.parent_id == source_id));
        assert!(records
            .iter()
            .any(|r| r.reason & USN_REASON_RENAME_NEW_NAME != 0 && r.parent_id == destination_id));
        assert_eq!(
            journal.path_by_id(id).unwrap(),
            fs::canonicalize(&linked).unwrap()
        );
    }

    #[test]
    #[ignore = "requires an accessible NTFS volume with an active USN journal"]
    fn directory_records_identify_directories() {
        let tmp = tempfile::tempdir().unwrap();
        let journal = Journal::open(tmp.path()).unwrap();
        let before = journal.snapshot().unwrap();
        let directory = tmp.path().join("nested");
        fs::create_dir(&directory).unwrap();
        let id = file_id(&Journal::open(&directory).unwrap().directory);
        let renamed = tmp.path().join("renamed");
        fs::rename(&directory, &renamed).unwrap();
        fs::remove_dir(&renamed).unwrap();
        let end = journal.snapshot().unwrap();
        let records = journal.read(before, end.next).unwrap();
        let reasons = records
            .iter()
            .filter(|r| r.file_id == id && r.attributes & FILE_ATTRIBUTE_DIRECTORY != 0)
            .fold(0, |reasons, record| reasons | record.reason);
        let expected = USN_REASON_FILE_CREATE
            | USN_REASON_FILE_DELETE
            | USN_REASON_RENAME_OLD_NAME
            | USN_REASON_RENAME_NEW_NAME;
        assert_eq!(reasons & expected, expected);
    }

    #[test]
    #[ignore = "requires an accessible NTFS volume with an active USN journal"]
    fn resolves_changed_parent_and_rejects_hard_links() {
        let tmp = tempfile::tempdir().unwrap();
        let journal = Journal::open(tmp.path()).unwrap();
        let before = journal.snapshot().unwrap();
        let path = tmp.path().join("file.txt");
        fs::write(&path, "created").unwrap();
        let id = file_id(&File::open(&path).unwrap());
        let end = journal.snapshot().unwrap();
        let records = journal.read(before, end.next).unwrap();
        let records: Vec<_> = records.into_iter().filter(|r| r.file_id == id).collect();
        assert!(!records.is_empty());
        let root = Root {
            path: tmp.path().to_path_buf(),
            recursive: true,
        };
        let mut filter = Filter::new(1);
        filter.insert(Journal::file_id(&journal.directory).unwrap());
        assert_eq!(
            Journal::affected_directories(&journal, &root, &records, &mut filter).unwrap(),
            HashSet::from([root.path.clone()])
        );
        fs::hard_link(&path, tmp.path().join("linked.txt")).unwrap();
        assert!(Journal::affected_directories(&journal, &root, &records, &mut filter).is_err());
    }

    #[test]
    #[ignore = "requires an accessible NTFS volume with an active USN journal"]
    fn skips_deleted_unrelated_file_and_parent() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let external = tmp.path().join("external");
        fs::create_dir(&data).unwrap();
        fs::create_dir(&external).unwrap();
        let journal = Journal::open(&data).unwrap();
        let before = journal.snapshot().unwrap();
        let root = Root {
            path: data,
            recursive: true,
        };
        let mut filter = Filter::new(1);
        filter.insert(before.root_id);
        let path = external.join("deleted.txt");
        fs::write(&path, "unrelated").unwrap();
        let id = file_id(&File::open(&path).unwrap());
        fs::remove_file(path).unwrap();
        fs::remove_dir(external).unwrap();
        let end = journal.snapshot().unwrap();
        let records: Vec<_> = journal
            .read(before, end.next)
            .unwrap()
            .into_iter()
            .filter(|record| record.file_id == id)
            .collect();
        assert!(!records.is_empty());
        assert!(journal.open_by_id(id).is_err());
        assert!(
            Journal::affected_directories(&journal, &root, &records, &mut filter)
                .unwrap()
                .is_empty()
        );
        let FileId::V2(id) = id else {
            panic!("expected an NTFS file ID")
        };
        filter.insert(id);
        assert!(Journal::affected_directories(&journal, &root, &records, &mut filter).is_err());
    }

    #[test]
    #[ignore = "requires an accessible NTFS volume with an active USN journal"]
    fn skips_unrelated_hard_link_changes_only_when_no_tracked_link_remains() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        fs::create_dir(&data).unwrap();
        let outside = tmp.path().join("outside.txt");
        let link = tmp.path().join("link.txt");
        fs::write(&outside, "outside").unwrap();
        let journal = Journal::open(&data).unwrap();
        let before = journal.snapshot().unwrap();
        let id = file_id(&File::open(&outside).unwrap());
        fs::hard_link(&outside, &link).unwrap();
        fs::remove_file(link).unwrap();
        let end = journal.snapshot().unwrap();
        let records: Vec<_> = journal
            .read(before, end.next)
            .unwrap()
            .into_iter()
            .filter(|record| record.file_id == id)
            .collect();
        assert!(records
            .iter()
            .any(|record| record.reason & USN_REASON_HARD_LINK_CHANGE != 0));
        let root = Root {
            path: data,
            recursive: true,
        };
        let mut filter = Filter::new(1);
        filter.insert(before.root_id);
        assert!(
            Journal::affected_directories(&journal, &root, &records, &mut filter)
                .unwrap()
                .is_empty()
        );
        let FileId::V2(id) = id else {
            panic!("expected an NTFS file ID")
        };
        filter.insert(id);
        assert!(Journal::affected_directories(&journal, &root, &records, &mut filter).is_err());
    }

    #[test]
    #[ignore = "requires an accessible NTFS volume with an active USN journal"]
    fn replays_only_affected_directory_with_unrelated_deleted_records() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let changed = data.join("changed");
        let untouched = data.join("untouched");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&changed).unwrap();
        fs::create_dir_all(&untouched).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(changed.join("changed.txt"), "old").unwrap();
        fs::write(untouched.join("sentinel.txt"), "sentinel").unwrap();
        let category = Category {
            id: "usn".into(),
            name: "usn".into(),
            order: 0,
            targets: vec![TargetRule {
                id: "target".into(),
                dir: data.to_string_lossy().into_owned(),
                match_type: "glob".into(),
                pattern: "*".into(),
                recursive: true,
            }],
            created_at: 0,
            updated_at: 0,
        };
        let index = Index::open(&tmp.path().join("index.db"), &[category.clone()]).unwrap();
        let roots = index.roots();
        let root = &roots.0[0];
        index.ensure_indexed(std::slice::from_ref(root)).unwrap();
        Journal::catch_up(&index, root).unwrap();
        let journal = Journal::open(&data).unwrap();
        let before = journal.snapshot().unwrap();
        let mut filter = Filter::build(&index, root, &before.volume_id).unwrap();
        super::super::lock(&index.writer)
            .execute("UPDATE files SET size = -1 WHERE name = 'sentinel.txt'", [])
            .unwrap();
        let content = "changed in place";
        fs::write(changed.join("changed.txt"), content).unwrap();
        let changed_id = file_id(&File::open(changed.join("changed.txt")).unwrap());
        let unrelated = outside.join("unrelated.txt");
        fs::write(&unrelated, "unrelated").unwrap();
        let unrelated_id = file_id(&File::open(&unrelated).unwrap());
        fs::remove_file(unrelated).unwrap();
        fs::remove_dir(outside).unwrap();
        let end = journal.snapshot().unwrap();
        let records: Vec<_> = journal
            .read(before, end.next)
            .unwrap()
            .into_iter()
            .filter(|record| record.file_id == changed_id || record.file_id == unrelated_id)
            .collect();
        assert!(records.iter().any(|record| record.file_id == changed_id));
        assert!(records.iter().any(|record| record.file_id == unrelated_id));
        {
            let _guard = super::super::lock(&index.usn_lock);
            Journal::replay_records(&index, &journal, root, &records, &mut filter).unwrap();
        }
        let indexed = index.list(&category).unwrap();
        assert_eq!(
            indexed
                .iter()
                .find(|f| f.name == "changed.txt")
                .unwrap()
                .size,
            content.len() as u64
        );
        let sentinel: i64 = super::super::lock(&index.reader)
            .query_row(
                "SELECT size FROM files WHERE name = 'sentinel.txt'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(sentinel, -1);

        let before = journal.snapshot().unwrap();
        let new_dir = changed.join("new");
        fs::create_dir(&new_dir).unwrap();
        let directory_id = file_id(&Journal::open(&new_dir).unwrap().directory);
        fs::write(new_dir.join("nested.txt"), "nested").unwrap();
        let nested_id = file_id(&File::open(new_dir.join("nested.txt")).unwrap());
        let moved = changed.join("moved");
        fs::rename(new_dir, &moved).unwrap();
        let end = journal.snapshot().unwrap();
        let records: Vec<_> = journal
            .read(before, end.next)
            .unwrap()
            .into_iter()
            .filter(|record| record.file_id == directory_id || record.file_id == nested_id)
            .collect();
        assert!(records.iter().any(|record| record.file_id == directory_id));
        assert!(records.iter().any(|record| record.file_id == nested_id));
        {
            let _guard = super::super::lock(&index.usn_lock);
            Journal::replay_records(&index, &journal, root, &records, &mut filter).unwrap();
        }
        assert!(index
            .list(&category)
            .unwrap()
            .iter()
            .any(|f| f.name == "nested.txt"));
        let sentinel: i64 = super::super::lock(&index.reader)
            .query_row(
                "SELECT size FROM files WHERE name = 'sentinel.txt'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(sentinel, -1);
    }

    #[test]
    #[ignore = "creates 10,000 files for an NTFS performance smoke test"]
    fn measures_usn_replay_on_ntfs() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let files_per_dir = match std::env::var("FILEDOCK_USN_BENCH_FILES_PER_DIR") {
            Ok(value) => value
                .parse::<usize>()
                .expect("invalid benchmark file count"),
            Err(std::env::VarError::NotPresent) => 200,
            Err(error) => panic!("invalid benchmark file count: {error}"),
        };
        assert!(files_per_dir > 0);
        fs::create_dir(&data).unwrap();
        for dir in 0..50 {
            let path = data.join(format!("dir-{dir:02}"));
            fs::create_dir(&path).unwrap();
            for file in 0..files_per_dir {
                fs::write(path.join(format!("file-{file:05}.txt")), "").unwrap();
            }
        }
        let category = Category {
            id: "usn".into(),
            name: "usn".into(),
            order: 0,
            targets: vec![TargetRule {
                id: "target".into(),
                dir: data.to_string_lossy().into_owned(),
                match_type: "glob".into(),
                pattern: "*".into(),
                recursive: true,
            }],
            created_at: 0,
            updated_at: 0,
        };
        let index = Index::open(&tmp.path().join("index.db"), &[category]).unwrap();
        let roots = index.roots();
        let root = &roots.0[0];
        let start = Instant::now();
        index.ensure_indexed(std::slice::from_ref(root)).unwrap();
        let build = start.elapsed();
        let start = Instant::now();
        Journal::catch_up(&index, root).unwrap();
        let baseline = start.elapsed();
        let start = Instant::now();
        index.reconcile(root, Level::Dirs, Duration::ZERO).unwrap();
        let level2 = start.elapsed();
        super::super::lock(&index.writer)
            .execute(
                "UPDATE files SET size = -1 WHERE dir_id = (SELECT id FROM dirs WHERE path = ?1)
                 AND name = 'file-00000.txt'",
                [super::super::store::path_s(&data.join("dir-49"))],
            )
            .unwrap();
        fs::write(data.join("dir-00").join("file-00000.txt"), "changed").unwrap();
        let start = Instant::now();
        Journal::catch_up(&index, root).unwrap();
        let replay = start.elapsed();
        let sentinel: i64 = super::super::lock(&index.reader)
            .query_row(
                "SELECT size FROM files WHERE dir_id = (SELECT id FROM dirs WHERE path = ?1)
                 AND name = 'file-00000.txt'",
                [super::super::store::path_s(&data.join("dir-49"))],
                |row| row.get(0),
            )
            .unwrap();
        eprintln!(
            "{} files: build={build:?}, initial-USN={baseline:?}, level2={level2:?}, replay={replay:?}, incremental={}",
            50 * files_per_dir,
            sentinel == -1
        );
    }

    #[test]
    #[ignore = "requires an accessible NTFS volume with an active USN journal"]
    fn catches_up_an_index_after_offline_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        fs::create_dir(&data).unwrap();
        fs::write(data.join("old.txt"), "old").unwrap();
        let category = Category {
            id: "usn".into(),
            name: "usn".into(),
            order: 0,
            targets: vec![TargetRule {
                id: "target".into(),
                dir: data.to_string_lossy().into_owned(),
                match_type: "glob".into(),
                pattern: "*".into(),
                recursive: true,
            }],
            created_at: 0,
            updated_at: 0,
        };
        let db = tmp.path().join("index.db");
        let index = Index::open(&db, std::slice::from_ref(&category)).unwrap();
        let roots = index.roots();
        let root = &roots.0[0];
        index.ensure_indexed(std::slice::from_ref(root)).unwrap();
        Journal::catch_up(&index, root).unwrap();
        assert!(index.checkpoints().unwrap().contains_key(root));
        let checkpoint = index.checkpoints().unwrap()[root].clone();
        super::super::lock(&index.writer)
            .execute_batch(
                "CREATE TRIGGER reject_usn_filter BEFORE UPDATE ON usn_filters
                 BEGIN SELECT RAISE(ABORT, 'test checkpoint failure'); END;",
            )
            .unwrap();
        fs::write(data.join("old.txt"), "pending checkpoint").unwrap();
        let error = Journal::catch_up(&index, root).unwrap_err();
        assert!(error.to_string().contains("test checkpoint failure"));
        assert_eq!(index.checkpoints().unwrap()[root], checkpoint);
        assert!(
            Journal::load_filter(&index, root, &checkpoint.0, checkpoint.1)
                .unwrap()
                .is_some()
        );
        super::super::lock(&index.writer)
            .execute_batch("DROP TRIGGER reject_usn_filter")
            .unwrap();
        Journal::catch_up(&index, root).unwrap();

        let journal = Journal::open(&data).unwrap();
        let before = journal.snapshot().unwrap();
        let mut filter = Filter::build(&index, root, &before.volume_id).unwrap();
        fs::write(data.join("old.txt"), "modified contents").unwrap();
        fs::write(data.join("new.txt"), "new").unwrap();
        let ids = [
            file_id(&File::open(data.join("old.txt")).unwrap()),
            file_id(&File::open(data.join("new.txt")).unwrap()),
        ];
        let end = journal.snapshot().unwrap();
        let records: Vec<_> = journal
            .read(before, end.next)
            .unwrap()
            .into_iter()
            .filter(|record| ids.contains(&record.file_id))
            .collect();
        assert!(ids
            .iter()
            .all(|id| records.iter().any(|record| record.file_id == *id)));
        let dirs = Journal::affected_directories(&journal, root, &records, &mut filter).unwrap();
        assert_eq!(dirs, HashSet::from([root.path.clone()]));
        {
            let _guard = super::super::lock(&index.usn_lock);
            index.apply_paths_locked(&dirs).unwrap();
        }
        let indexed = index.list(&category).unwrap();
        assert_eq!(indexed.len(), 2);
        assert_eq!(
            indexed.iter().find(|f| f.name == "old.txt").unwrap().size,
            "modified contents".len() as u64
        );
        drop(index);
        let index = Index::open(&db, std::slice::from_ref(&category)).unwrap();
        Journal::catch_up(&index, root).unwrap();
        fs::rename(data.join("old.txt"), data.join("renamed.txt")).unwrap();
        fs::remove_file(data.join("new.txt")).unwrap();
        fs::create_dir(data.join("sub")).unwrap();
        fs::write(data.join("sub").join("nested.txt"), "nested").unwrap();
        Journal::catch_up(&index, root).unwrap();
        let mut indexed: Vec<_> = index
            .list(&category)
            .unwrap()
            .into_iter()
            .map(|f| (f.path, f.size))
            .collect();
        let mut scanned: Vec<_> = scan_category(&category)
            .into_iter()
            .map(|f| (f.path, f.size))
            .collect();
        indexed.sort();
        scanned.sort();
        assert_eq!(indexed, scanned);

        super::super::lock(&index.writer)
            .execute("UPDATE usn_filters SET data = zeroblob(length(data))", [])
            .unwrap();
        let content = "changed after filter corruption";
        fs::write(data.join("renamed.txt"), content).unwrap();
        Journal::catch_up(&index, root).unwrap();
        assert_eq!(
            index
                .list(&category)
                .unwrap()
                .iter()
                .find(|f| f.name == "renamed.txt")
                .unwrap()
                .size,
            content.len() as u64
        );

        let external_link = tmp.path().join("external-link.txt");
        fs::hard_link(data.join("renamed.txt"), &external_link).unwrap();
        let content = "content modified outside the monitored root";
        fs::write(&external_link, content).unwrap();
        fs::remove_file(external_link).unwrap();
        Journal::catch_up(&index, root).unwrap();
        let indexed = index.list(&category).unwrap();
        let modified = indexed.iter().find(|f| f.name == "renamed.txt").unwrap();
        assert_eq!(modified.size, content.len() as u64);
    }

    #[test]
    #[ignore = "requires an accessible NTFS volume with an active USN journal"]
    fn refuses_checkpoint_for_incomplete_index() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        fs::create_dir(&data).unwrap();
        let category = Category {
            id: "usn".into(),
            name: "usn".into(),
            order: 0,
            targets: vec![TargetRule {
                id: "target".into(),
                dir: data.to_string_lossy().into_owned(),
                match_type: "glob".into(),
                pattern: "*".into(),
                recursive: true,
            }],
            created_at: 0,
            updated_at: 0,
        };
        let index = Index::open(&tmp.path().join("index.db"), &[category]).unwrap();
        let roots = index.roots();
        let root = &roots.0[0];
        index.ensure_indexed(std::slice::from_ref(root)).unwrap();
        super::super::lock(&index.writer)
            .execute("UPDATE roots SET walk_errors = 1", [])
            .unwrap();
        assert!(Journal::catch_up(&index, root).is_err());
        assert!(index.checkpoints().unwrap().is_empty());
    }

    #[test]
    #[ignore = "requires an accessible NTFS volume with an active USN journal"]
    fn catches_up_a_root_that_appeared_after_indexing() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let category = Category {
            id: "usn".into(),
            name: "usn".into(),
            order: 0,
            targets: vec![TargetRule {
                id: "target".into(),
                dir: data.to_string_lossy().into_owned(),
                match_type: "glob".into(),
                pattern: "*".into(),
                recursive: true,
            }],
            created_at: 0,
            updated_at: 0,
        };
        let index = Index::open(&tmp.path().join("index.db"), &[category.clone()]).unwrap();
        let roots = index.roots();
        let root = &roots.0[0];
        index.ensure_indexed(std::slice::from_ref(root)).unwrap();
        fs::create_dir(&data).unwrap();
        fs::write(data.join("new.txt"), "new").unwrap();
        Journal::catch_up(&index, root).unwrap();
        assert_eq!(index.list(&category).unwrap()[0].name, "new.txt");
        assert!(index.checkpoints().unwrap().contains_key(root));
    }

    #[cfg(feature = "experimental-usn")]
    #[test]
    #[ignore = "requires an accessible NTFS volume with an active USN journal"]
    fn periodic_refresh_initializes_indexed_roots_and_backs_off_failures() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let cold = tmp.path().join("cold");
        fs::create_dir(&data).unwrap();
        fs::create_dir(&cold).unwrap();
        fs::write(data.join("file.txt"), "file").unwrap();
        let category = Category {
            id: "usn".into(),
            name: "usn".into(),
            order: 0,
            targets: vec![
                TargetRule {
                    id: "target".into(),
                    dir: data.to_string_lossy().into_owned(),
                    match_type: "glob".into(),
                    pattern: "*".into(),
                    recursive: true,
                },
                TargetRule {
                    id: "cold".into(),
                    dir: cold.to_string_lossy().into_owned(),
                    match_type: "glob".into(),
                    pattern: "*".into(),
                    recursive: true,
                },
            ],
            created_at: 0,
            updated_at: 0,
        };
        let index = Index::open(&tmp.path().join("index.db"), &[category]).unwrap();
        let roots = index.roots();
        let root = roots.0.iter().find(|root| root.path == data).unwrap();
        let cold_root = roots.0.iter().find(|root| root.path == cold).unwrap();
        index.ensure_indexed(std::slice::from_ref(root)).unwrap();
        assert!(index.checkpoints().unwrap().is_empty());
        let mut pending = HashMap::new();
        super::super::tasks::refresh_usn_roots(&index, &mut pending).unwrap();
        assert!(index.checkpoints().unwrap().contains_key(root));
        assert!(index.cold_roots().unwrap().contains(cold_root));
        assert!(pending.is_empty());

        super::super::lock(&index.writer)
            .execute(
                "UPDATE roots SET journal_id = NULL, checkpoint = NULL, walk_errors = 1",
                [],
            )
            .unwrap();
        super::super::tasks::refresh_usn_roots(&index, &mut pending).unwrap();
        let attempted = pending[root];
        super::super::tasks::refresh_usn_roots(&index, &mut pending).unwrap();
        assert_eq!(pending[root], attempted);
        assert!(index.checkpoints().unwrap().is_empty());
    }

    #[test]
    #[ignore = "requires FILEDOCK_USN_SECOND_VOLUME pointing to a writable second NTFS volume"]
    fn rejects_a_checkpoint_from_another_volume() {
        let Ok(second_volume) = std::env::var("FILEDOCK_USN_SECOND_VOLUME") else {
            eprintln!("FILEDOCK_USN_SECOND_VOLUME not set");
            return;
        };
        let tmp = tempfile::tempdir().unwrap();
        let foreign = tempfile::tempdir_in(second_volume).unwrap();
        let data = tmp.path().join("data");
        fs::create_dir(&data).unwrap();
        fs::write(data.join("file.txt"), "old").unwrap();
        let category = Category {
            id: "usn".into(),
            name: "usn".into(),
            order: 0,
            targets: vec![TargetRule {
                id: "target".into(),
                dir: data.to_string_lossy().into_owned(),
                match_type: "glob".into(),
                pattern: "*".into(),
                recursive: true,
            }],
            created_at: 0,
            updated_at: 0,
        };
        let index = Index::open(&tmp.path().join("index.db"), &[category.clone()]).unwrap();
        let roots = index.roots();
        let root = &roots.0[0];
        index.ensure_indexed(std::slice::from_ref(root)).unwrap();
        let local = Journal::checkpoint(root).unwrap();
        let foreign_root = Root {
            path: foreign.path().to_path_buf(),
            recursive: true,
        };
        let other = Journal::checkpoint(&foreign_root).unwrap();
        assert_ne!(local.volume_id, other.volume_id);
        let filter = Filter::build(&index, root, &local.volume_id).unwrap();
        let foreign_checkpoint = Snapshot {
            volume_id: other.volume_id,
            ..local
        };
        Journal::save_checkpoint(&index, root, foreign_checkpoint, &filter).unwrap();
        let content = "changed after foreign checkpoint";
        fs::write(data.join("file.txt"), content).unwrap();
        Journal::catch_up(&index, root).unwrap();
        assert_eq!(index.list(&category).unwrap()[0].size, content.len() as u64);
        assert_eq!(index.checkpoints().unwrap()[root].0, local.identifier());
    }

    #[test]
    #[ignore = "requires an accessible NTFS volume with an active USN journal"]
    fn saves_checkpoint_captured_before_initial_indexing() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        fs::create_dir(&data).unwrap();
        let category = Category {
            id: "usn".into(),
            name: "usn".into(),
            order: 0,
            targets: vec![TargetRule {
                id: "target".into(),
                dir: data.to_string_lossy().into_owned(),
                match_type: "glob".into(),
                pattern: "*".into(),
                recursive: true,
            }],
            created_at: 0,
            updated_at: 0,
        };
        let index = Index::open(&tmp.path().join("index.db"), &[category]).unwrap();
        let roots = index.roots();
        let root = &roots.0[0];
        let checkpoint = Journal::checkpoint(root).unwrap();
        fs::write(data.join("new.txt"), "new").unwrap();
        let built = index.ensure_indexed(std::slice::from_ref(root)).unwrap();
        assert_eq!(built, vec![root.clone()]);
        let filter = Filter::build(&index, root, &checkpoint.volume_id).unwrap();
        let file = File::open(data.join("new.txt")).unwrap();
        let FileId::V2(id) = file_id(&file) else {
            panic!("expected an NTFS file ID");
        };
        assert!(filter.contains(id));
        drop(file);
        Journal::save_initial_checkpoint(&index, root, checkpoint).unwrap();
        assert_eq!(index.checkpoints().unwrap()[root].1, checkpoint.next as u64);
        Journal::catch_up(&index, root).unwrap();
        fs::rename(&data, tmp.path().join("old-root")).unwrap();
        fs::create_dir(&data).unwrap();
        let replacement = Journal::checkpoint(root).unwrap();
        assert_ne!(checkpoint.identifier(), replacement.identifier());
        assert!(validate_range(checkpoint, replacement, replacement.next).is_err());
    }
}
