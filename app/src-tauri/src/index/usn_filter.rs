//! Conservative membership filter for file references present at a checkpoint.

use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;

use windows_sys::Win32::Foundation::ERROR_NO_MORE_FILES;
use windows_sys::Win32::Storage::FileSystem::{
    FileIdBothDirectoryInfo, FileIdBothDirectoryRestartInfo, GetFileInformationByHandle,
    GetFileInformationByHandleEx, BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_ID_BOTH_DIR_INFO, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES,
};

use super::{reconcile, Index, Root};

const HEADER: &[u8; 8] = b"USNBF001";
const MIN_BYTES: usize = 64 * 1024;
const MAX_BYTES: usize = 16 * 1024 * 1024;

pub(super) struct Filter {
    bits: Vec<u8>,
}

fn mix(mut value: u64) -> u64 {
    value = (value ^ (value >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    value = (value ^ (value >> 27)).wrapping_mul(0x94d049bb133111eb);
    value ^ (value >> 31)
}

fn checksum(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf29ce484222325, |state, byte| {
        (state ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
    })
}

impl Filter {
    pub(super) fn new(count: usize) -> Self {
        let bytes = count.saturating_mul(2).clamp(MIN_BYTES, MAX_BYTES);
        Self {
            bits: vec![0; bytes],
        }
    }

    fn positions(&self, id: u64) -> [usize; 5] {
        let first = mix(id ^ 0x9e3779b97f4a7c15);
        let step = mix(id ^ 0xd1b54a32d192ed03) | 1;
        std::array::from_fn(|i| {
            (first.wrapping_add((i as u64).wrapping_mul(step)) % (self.bits.len() as u64 * 8))
                as usize
        })
    }

    pub(super) fn insert(&mut self, id: u64) {
        for bit in self.positions(id) {
            self.bits[bit / 8] |= 1 << (bit % 8);
        }
    }

    pub(super) fn contains(&self, id: u64) -> bool {
        self.positions(id)
            .into_iter()
            .all(|bit| self.bits[bit / 8] & (1 << (bit % 8)) != 0)
    }

    pub(super) fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(HEADER.len() + 8 + self.bits.len());
        bytes.extend_from_slice(HEADER);
        bytes.extend_from_slice(&checksum(&self.bits).to_le_bytes());
        bytes.extend_from_slice(&self.bits);
        bytes
    }

    pub(super) fn decode(bytes: Vec<u8>) -> io::Result<Self> {
        if !bytes.starts_with(HEADER)
            || bytes.len() < HEADER.len() + 8 + MIN_BYTES
            || bytes.len() > HEADER.len() + 8 + MAX_BYTES
        {
            return Err(io::Error::new(ErrorKind::InvalidData, "invalid USN filter"));
        }
        let stored = u64::from_le_bytes(bytes[HEADER.len()..HEADER.len() + 8].try_into().unwrap());
        let bits = &bytes[HEADER.len() + 8..];
        if checksum(bits) != stored {
            return Err(io::Error::new(ErrorKind::InvalidData, "corrupt USN filter"));
        }
        Ok(Self {
            bits: bits.to_vec(),
        })
    }

    pub(super) fn build(index: &Index, root: &Root, volume_id: &[u8; 36]) -> super::IResult<Self> {
        let (dirs, count) = {
            let conn = super::lock(&index.reader);
            let dirs = reconcile::load_dirs(&conn, root)?;
            let count: i64 = conn.query_row("SELECT COUNT(*) FROM files", [], |r| r.get(0))?;
            (dirs, count)
        };
        if dirs.is_empty() || !dirs.iter().any(|dir| dir.path == root.path) {
            return Err(io::Error::new(ErrorKind::NotFound, "USN root is not indexed").into());
        }
        let mut filter = Self::new((count as usize).saturating_add(dirs.len()));
        for dir in dirs {
            enumerate(&dir.path, volume_id, &mut filter)?;
        }
        Ok(filter)
    }
}

#[repr(align(8))]
struct Buffer([u8; 64 * 1024]);

fn enumerate(path: &Path, volume_id: &[u8; 36], filter: &mut Filter) -> io::Result<()> {
    let directory = OpenOptions::new()
        .access_mode(FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES)
        .share_mode(7)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    if &super::usn::Journal::volume_id(&directory)? != volume_id {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "USN root crosses volumes",
        ));
    }
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the directory handle and output buffer are valid.
    if unsafe { GetFileInformationByHandle(directory.as_raw_handle() as _, &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let id = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    if id == 0 {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "invalid directory file ID",
        ));
    }
    filter.insert(id);
    read_directory(&directory, filter)
}

fn read_directory(directory: &File, filter: &mut Filter) -> io::Result<()> {
    let mut buffer = Box::new(Buffer([0; 64 * 1024]));
    let mut class = FileIdBothDirectoryRestartInfo;
    loop {
        buffer.0.fill(0);
        // SAFETY: the directory handle is live and the aligned buffer is writable.
        let ok = unsafe {
            GetFileInformationByHandleEx(
                directory.as_raw_handle() as _,
                class,
                buffer.0.as_mut_ptr().cast(),
                buffer.0.len() as u32,
            )
        };
        if ok == 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) {
                return Ok(());
            }
            return Err(error);
        }
        class = FileIdBothDirectoryInfo;
        let mut offset = 0usize;
        let id_offset = std::mem::offset_of!(FILE_ID_BOTH_DIR_INFO, FileId);
        let name_offset = std::mem::offset_of!(FILE_ID_BOTH_DIR_INFO, FileName);
        let name_len_offset = std::mem::offset_of!(FILE_ID_BOTH_DIR_INFO, FileNameLength);
        loop {
            let data = buffer.0.get(offset..).ok_or_else(|| {
                io::Error::new(ErrorKind::InvalidData, "invalid directory entry offset")
            })?;
            if data.len() < id_offset + 8 {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    "truncated directory entry",
                ));
            }
            let next = u32::from_le_bytes(data[..4].try_into().unwrap()) as usize;
            let id = u64::from_le_bytes(data[id_offset..id_offset + 8].try_into().unwrap());
            let name_len = u32::from_le_bytes(
                data[name_len_offset..name_len_offset + 4]
                    .try_into()
                    .unwrap(),
            ) as usize;
            let name_end = name_offset.checked_add(name_len).ok_or_else(|| {
                io::Error::new(ErrorKind::InvalidData, "invalid directory entry name")
            })?;
            if name_len % 2 != 0 || (next != 0 && (next < name_end || next > data.len())) {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    "invalid directory entry",
                ));
            }
            let name = data.get(name_offset..name_end).ok_or_else(|| {
                io::Error::new(ErrorKind::InvalidData, "invalid directory entry name")
            })?;
            if id == 0 {
                return Err(io::Error::new(ErrorKind::InvalidData, "invalid file ID"));
            }
            if name != [b'.', 0] && name != [b'.', 0, b'.', 0] {
                filter.insert(id);
            }
            if next == 0 {
                break;
            }
            if next < id_offset + 8 {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    "invalid directory entry",
                ));
            }
            offset = offset.checked_add(next).ok_or_else(|| {
                io::Error::new(ErrorKind::InvalidData, "invalid directory entry offset")
            })?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_round_trips_without_losing_references() {
        let mut filter = Filter::new(1000);
        for id in 0..1000 {
            filter.insert(id);
        }
        let restored = Filter::decode(filter.encode()).unwrap();
        assert!((0..1000).all(|id| restored.contains(id)));
        assert!(Filter::decode(vec![0; 20]).is_err());
        let mut corrupt = filter.encode();
        corrupt[100] ^= 1;
        assert!(Filter::decode(corrupt).is_err());
    }

    #[test]
    #[ignore = "tests filter behavior at five million references"]
    fn filter_handles_five_million_references() {
        let start = std::time::Instant::now();
        let mut filter = Filter::new(5_000_000);
        for id in 0..5_000_000 {
            filter.insert(id);
        }
        assert!((0..5_000_000).all(|id| filter.contains(id)));
        let false_positives = (5_000_000..5_100_000)
            .filter(|&id| filter.contains(id))
            .count();
        assert!(
            false_positives <= 300,
            "unexpected false-positive rate: {false_positives}/100000"
        );
        let encoded = filter.encode();
        eprintln!(
            "5,000,000 IDs: {} bytes, {false_positives}/100000 false positives, {:?}",
            encoded.len(),
            start.elapsed()
        );
        let restored = Filter::decode(encoded).unwrap();
        assert!((0..5_000_000).all(|id| restored.contains(id)));
    }

    #[test]
    #[ignore = "requires an accessible NTFS volume"]
    fn enumerates_multiple_batches_of_file_ids() {
        let tmp = tempfile::tempdir().unwrap();
        let mut ids = Vec::new();
        for i in 0..1800 {
            let path = tmp.path().join(format!("file-{i:04}"));
            std::fs::write(&path, "").unwrap();
            if i % 100 == 0 {
                ids.push(super::super::usn::Journal::file_id(&File::open(path).unwrap()).unwrap());
            }
        }
        let directory = OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(7)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(tmp.path())
            .unwrap();
        let volume_id = super::super::usn::Journal::volume_id(&directory).unwrap();
        let mut filter = Filter::new(ids.len());
        enumerate(tmp.path(), &volume_id, &mut filter).unwrap();
        assert!(ids.into_iter().all(|id| filter.contains(id)));
    }
}
