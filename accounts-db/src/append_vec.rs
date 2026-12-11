//! Persistent storage for accounts.
//!
//! For more information, see:
//!
//! <https://docs.anza.xyz/implemented-proposals/persistent-account-storage>

mod meta;

#[cfg(feature = "dev-context-only-utils")]
pub use meta::StoredAccountMeta;
#[cfg(not(feature = "dev-context-only-utils"))]
use meta::StoredAccountMeta;
use {
    crate::{
        account_storage::{
            meta_entry_read::{
                AccountFromMetaEntry, AccountMetaOwned, META_ENTRY_BUFFER_SIZE, MetaEntryBuffer,
            },
            stored_account_info::{StoredAccountInfo, StoredAccountInfoWithoutData},
        },
        accounts_file::StoredAccountsInfo,
        storable_accounts::StorableAccounts,
        u64_align,
    },
    agave_fs::{
        FileInfo, FileSize,
        buffered_reader::{
            BufferedReader, FileBufRead, RequiredLenBufFileRead, RequiredLenBufRead as _,
        },
        file_io::read_into_buffer,
    },
    log::*,
    meta::{AccountMeta, StoredAccountNoData, StoredMeta},
    solana_account::{AccountSharedData, ReadableAccount},
    solana_pubkey::Pubkey,
    solana_system_interface::MAX_PERMITTED_DATA_LENGTH,
    std::{
        self,
        convert::TryFrom,
        fs::{File, OpenOptions, remove_file},
        io::{self, BufWriter, Seek, SeekFrom},
        iter::ExactSizeIterator,
        mem::{self, MaybeUninit, offset_of},
        ops::ControlFlow,
        path::{Path, PathBuf},
        range::Range,
        slice,
        sync::{
            Mutex, MutexGuard,
            atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        },
    },
    thiserror::Error,
};

/// size of the fixed sized fields in an append vec
/// we need to add data len and align it to get the actual stored size
pub const STORE_META_OVERHEAD: usize = 136;

// Ensure the STORE_META_OVERHEAD constant remains accurate
const _: () = assert!(
    STORE_META_OVERHEAD
        == mem::size_of::<StoredMeta>()
            + mem::size_of::<AccountMeta>()
            + mem::size_of::<ObsoleteAccountHash>()
);

pub const MAXIMUM_APPEND_VEC_FILE_SIZE: u64 = 16 * 1024 * 1024 * 1024; // 16 GiB

// append vec entries are 8-byte aligned
const APPEND_VEC_OFFSET_ALIGNMENT: u32 = 1 << APPEND_VEC_OFFSET_ALIGNMENT_LOG2;
const APPEND_VEC_OFFSET_ALIGNMENT_LOG2: u32 = 3;
const _: () = assert!(APPEND_VEC_OFFSET_ALIGNMENT == 8);

// given a 16 GiB max append vec size, this is the max logical offset
const MAX_LOGICAL_OFFSET: LogicalOffset = (1 << 31) - 1;

type LogicalOffset = u32;
type FileOffset = u64;

pub type Result<T> = std::result::Result<T, AppendVecError>;

/// An enum for AppendVec related errors.
#[derive(Error, Debug)]
pub enum AppendVecError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),

    #[error("too small file size {0} for AppendVec")]
    FileSizeTooSmall(usize),

    #[error("too large file size {0} for AppendVec")]
    FileSizeTooLarge(usize),

    #[error("incorrect layout/length/data in the appendvec at path {}", .0.display())]
    IncorrectLayout(PathBuf),

    #[error("offset ({0}) is larger than file size ({1})")]
    OffsetOutOfBounds(usize, usize),
}

/// A slice whose contents are known to be valid.
/// The slice contains no undefined bytes.
#[derive(Debug, Copy, Clone)]
struct ValidSlice<'a>(&'a [u8]);

impl<'a> ValidSlice<'a> {
    #[inline(always)]
    fn new(data: &'a [u8]) -> Self {
        Self(data)
    }

    #[inline(always)]
    fn len(&self) -> usize {
        self.0.len()
    }
}

/// offsets to help navigate the persisted format of `AppendVec`
#[derive(Debug)]
struct AccountOffsets {
    /// offset to the end of the &[u8] data
    offset_to_end_of_data: FileOffset,
}

/// Appends land in page cache, so the buffer only amortizes write syscalls. Gains flatten out
/// above 64KiB, so the capacity stays small to avoid oversized allocations.
const APPEND_BUFFER_CAPACITY: usize = 256 * 1024;

/// Validates and serializes appends (when `append_guard` is called) such that only
/// writable AppendVec is updated and only from a single thread at a time.
#[derive(Debug)]
enum ReadWriteState {
    ReadOnly,
    Writable {
        /// A lock used to serialize append operations.
        append_lock: Mutex<()>,
    },
}

impl ReadWriteState {
    fn new(allow_writes: bool) -> Self {
        if allow_writes {
            Self::Writable {
                append_lock: Mutex::new(()),
            }
        } else {
            Self::ReadOnly
        }
    }

    fn append_guard(&self) -> MutexGuard<'_, ()> {
        match self {
            Self::ReadOnly => panic!("append not allowed in read-only state"),
            Self::Writable { append_lock } => append_lock.lock().unwrap(),
        }
    }
}

/// A thread-safe, file-backed block of memory used to store `Account` instances. Append operations
/// are serialized using `read_write_state`'s internal lock such that only one thread updates the
/// file at a time. No restrictions are placed on reading. That is, one may read items from one
/// thread while another is appending new items.
#[derive(Debug)]
pub struct AppendVec {
    /// The file path where the data is stored.
    path: PathBuf,

    /// the underlying file that backs this storage
    file: File,

    /// Guards and serializes writes if allowed
    read_write_state: ReadWriteState,

    /// The number of bytes used to store items, not the number of items.
    current_len: AtomicUsize,

    /// The number of bytes available for storing items.
    file_size: u64,

    /// if true, remove file when dropped
    remove_file_on_drop: AtomicBool,

    /// Flags if the append vec is dirty or not.
    /// Since fastboot requires that all storages are flushed to disk, be smart about it.
    /// AppendVecs are (almost) always write-once.  The common case is that an AppendVec
    /// will only need to be flushed once.  This avoids unnecessary syscalls/kernel work
    /// when nothing in the AppendVec has changed.
    is_dirty: AtomicBool,
}

const PAGE_SIZE: usize = 4 * 1024;

const _: () = const {
    assert!(align_of::<MetaEntryBuffer>() >= align_of::<StoredMeta>());
    assert!(align_of::<MetaEntryBuffer>() >= align_of::<AccountMeta>());
    assert!(META_ENTRY_BUFFER_SIZE >= PAGE_SIZE);
};

pub struct AppendVecStat {
    pub files_open: AtomicU64,
    pub files_dirty: AtomicU64,
}

pub static APPEND_VEC_STATS: AppendVecStat = AppendVecStat {
    files_open: AtomicU64::new(0),
    files_dirty: AtomicU64::new(0),
};

impl Drop for AppendVec {
    fn drop(&mut self) {
        APPEND_VEC_STATS.files_open.fetch_sub(1, Ordering::Relaxed);

        if *self.is_dirty.get_mut() {
            APPEND_VEC_STATS.files_dirty.fetch_sub(1, Ordering::Relaxed);
        }

        if self.remove_file_on_drop.load(Ordering::Acquire) {
            // If we're reopening in readonly mode, we don't delete the file. See
            // AppendVec::reopen_as_readonly.
            if let Err(err) = remove_file(&self.path) {
                // promote this to panic soon.
                // disabled due to many false positive warnings while running tests.
                // blocked by rpc's upgrade to jsonrpc v17
                warn!("AppendVec failed to remove {}: {err}", self.path.display());
            }
        }
    }
}

impl AppendVec {
    /// Creates a new AppendVec at path `file` with `size` bytes.
    pub fn new(file: impl Into<PathBuf>, size: usize) -> Self {
        let file = file.into();
        let initial_len = 0;
        AppendVec::sanitize_len_and_size(initial_len, size).unwrap();

        let _ignored = remove_file(&file);

        let data = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&file)
            .map_err(|e| {
                panic!(
                    "Unable to create data file {} in current dir({:?}): {:?}",
                    file.display(),
                    std::env::current_dir(),
                    e
                );
            })
            .unwrap();

        // Theoretical performance optimization: set the logical/inode size
        // so that we don't have to resize it later, which may be expensive.
        let size = u64::try_from(size).unwrap();
        data.set_len(size).unwrap();

        APPEND_VEC_STATS.files_open.fetch_add(1, Ordering::Relaxed);

        AppendVec {
            path: file,
            file: data,
            // writable state's mutex forces append to be single threaded, but concurrent with
            // reads
            read_write_state: ReadWriteState::new(true),
            current_len: AtomicUsize::new(initial_len),
            file_size: size,
            remove_file_on_drop: AtomicBool::new(true),
            is_dirty: AtomicBool::new(false),
        }
    }

    fn sanitize_len_and_size(current_len: usize, file_size: usize) -> Result<()> {
        if file_size == 0 {
            Err(AppendVecError::FileSizeTooSmall(file_size))
        } else if usize::try_from(MAXIMUM_APPEND_VEC_FILE_SIZE)
            .map(|max| file_size > max)
            .unwrap_or(true)
        {
            Err(AppendVecError::FileSizeTooLarge(file_size))
        } else if current_len > file_size {
            Err(AppendVecError::OffsetOutOfBounds(current_len, file_size))
        } else {
            Ok(())
        }
    }

    /// Flushes contents to disk
    pub fn flush(&self) -> Result<()> {
        // Check to see if we're actually dirty before flushing.
        let should_flush = self.is_dirty.swap(false, Ordering::AcqRel);
        if should_flush {
            self.file.sync_all()?;
            APPEND_VEC_STATS.files_dirty.fetch_sub(1, Ordering::Relaxed);
        }
        Ok(())
    }

    /// Detach the on-disk file from this AppendVec's lifetime so dropping the AppendVec no
    /// longer removes the file. Used when ownership of the file is being handed off (e.g. to a
    /// bank snapshot's storages list that needs the file to outlive validator exit).
    pub fn disable_remove_on_drop(&self) {
        self.remove_file_on_drop.store(false, Ordering::Release);
    }

    /// Return AppendVec opened in read-only file-io mode or `None` if it already is such
    pub(crate) fn reopen_as_readonly_file_io(&self) -> Result<Option<Self>> {
        if matches!(self.read_write_state, ReadWriteState::ReadOnly) {
            // Already in read-only mode; nothing to do.
            return Ok(None);
        }

        // we are re-opening the file, so don't remove the file on disk when the old one is dropped
        self.remove_file_on_drop.store(false, Ordering::Release);

        // The file should have already been sanitized. Don't need to check when we open the file again.
        let file_info = FileInfo::new_from_path(&self.path)?;
        let mut new = AppendVec::new_from_file_info_unchecked(file_info, self.len())?;
        if self.is_dirty.swap(false, Ordering::AcqRel) {
            // *move* the dirty-ness to the new append vec
            *new.is_dirty.get_mut() = true;
        }
        Ok(Some(new))
    }

    /// Returns the number of bytes, *not items*, used in the AppendVec
    pub fn len(&self) -> usize {
        self.current_len.load(Ordering::Acquire)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns the total number of bytes, *not items*, the AppendVec can hold
    pub fn capacity(&self) -> u64 {
        self.file_size
    }

    /// Creates a new AppendVec for the underlying storage at `file_info`
    ///
    /// This version of `new()` may only be called when reconstructing storages as part of startup.
    /// The storage length is taken to be the full file size; this is trusted and relies on later
    /// index generation or accounts verification to ensure it is valid.
    pub fn new_for_startup(file_info: FileInfo) -> Result<Self> {
        let current_len = file_info.size as usize;
        Self::new_from_file_info_unchecked(file_info, current_len)
    }

    /// Creates an appendvec in read-only mode from existing `FileInfo` and without full data checks
    ///
    /// Validation of account data and counting the number of accounts is skipped.
    pub fn new_from_file_info_unchecked(file_info: FileInfo, current_len: usize) -> Result<Self> {
        Self::sanitize_len_and_size(current_len, file_info.size as usize)?;

        APPEND_VEC_STATS.files_open.fetch_add(1, Ordering::Relaxed);

        Ok(AppendVec {
            path: file_info.path,
            file: file_info.file,
            read_write_state: ReadWriteState::ReadOnly,
            current_len: AtomicUsize::new(current_len),
            file_size: file_info.size,
            remove_file_on_drop: AtomicBool::new(true),
            is_dirty: AtomicBool::new(false),
        })
    }

    /// Opens the AppendVec at `path` for use by `store-tool`
    #[cfg(feature = "dev-context-only-utils")]
    pub fn new_for_store_tool(path: impl Into<PathBuf>) -> Result<Self> {
        let file_info = FileInfo::new_from_path(path)?;
        let file_size = file_info.size;
        Self::new_from_file_info_unchecked(file_info, file_size as usize)
    }

    /// Get a reference to the data at `offset` of `size` bytes if that slice
    /// doesn't overrun the internal buffer. Otherwise return None.
    /// Also return the offset of the first byte after the requested data that
    /// falls on a 64-byte boundary.
    fn get_slice(slice: ValidSlice<'_>, offset: usize, size: usize) -> Option<(&[u8], usize)> {
        // SAFETY: Wrapping math is safe here because if `end` does wrap, the Range
        // parameter to `.get()` will be invalid, and `.get()` will correctly return None.
        let end = offset.wrapping_add(size);
        slice
            .0
            .get(offset..end)
            .map(|subslice| (subslice, u64_align!(end)))
    }

    /// Return a reference to the type at `offset` if its data doesn't overrun the internal buffer.
    /// Otherwise return None. Also return the offset of the first byte after the requested data
    /// that falls on a 64-byte boundary.
    fn get_type<T>(slice: ValidSlice<'_>, offset: usize) -> Option<(&T, usize)> {
        let (data, next) = Self::get_slice(slice, offset, mem::size_of::<T>())?;
        let ptr = data.as_ptr().cast();
        //UNSAFE: The cast is safe because the slice is aligned and fits into the memory
        //and the lifetime of the &T is tied to self, which holds the underlying memory map
        Some((unsafe { &*ptr }, next))
    }

    /// Calls `callback` with the stored account at `logical_offset`.
    ///
    /// Returns `None` if there is no account at `logical_offset`, otherwise returns the result of
    /// `callback` in `Some`.
    ///
    /// This fn does *not* load the account's data, just the data length.  If the data is needed,
    /// use `get_stored_account_callback()` instead.  However, prefer this fn when possible.
    pub fn get_stored_account_without_data_callback<Ret>(
        &self,
        logical_offset: LogicalOffset,
        mut callback: impl for<'local> FnMut(StoredAccountInfoWithoutData<'local>) -> Ret,
    ) -> Option<Ret> {
        let offset = file_offset_from_logical(logical_offset);
        self.get_stored_account_no_data_callback(offset, |stored_account| {
            let account = StoredAccountInfoWithoutData {
                pubkey: stored_account.pubkey(),
                lamports: stored_account.lamports(),
                owner: stored_account.owner(),
                data_len: stored_account.data_len() as usize,
                executable: stored_account.executable(),
                rent_epoch: stored_account.rent_epoch(),
            };
            callback(account)
        })
    }

    /// Calls `callback` with the stored account at `logical_offset`.
    ///
    /// Returns `None` if there is no account at `logical_offset`, otherwise returns the result of
    /// `callback` in `Some`.
    ///
    /// This fn *does* load the account's data.  If the data is not needed,
    /// use `get_stored_account_without_data_callback()` instead.
    pub fn get_stored_account_callback<Ret>(
        &self,
        logical_offset: LogicalOffset,
        mut callback: impl for<'local> FnMut(StoredAccountInfo<'local>) -> Ret,
    ) -> Option<Ret> {
        let offset = file_offset_from_logical(logical_offset);
        self.get_stored_account_meta_callback(offset, |stored_account_meta| {
            let account = StoredAccountInfo {
                pubkey: stored_account_meta.pubkey(),
                lamports: stored_account_meta.lamports(),
                owner: stored_account_meta.owner(),
                data: stored_account_meta.data(),
                executable: stored_account_meta.executable(),
                rent_epoch: stored_account_meta.rent_epoch(),
            };
            callback(account)
        })
    }

    /// calls `callback` with the stored account metadata for the account at `offset` if its data doesn't overrun
    /// the internal buffer. Otherwise return None.
    ///
    /// Prefer get_stored_account_callback() when possible, as it does not contain file format
    /// implementation details, and thus potentially can read less and be faster.
    fn get_stored_account_meta_callback<Ret>(
        &self,
        offset: FileOffset,
        mut callback: impl for<'local> FnMut(StoredAccountMeta<'local>) -> Ret,
    ) -> Option<Ret> {
        // 4096 was just picked to be a single page size
        let mut buf = [MaybeUninit::<u8>::uninit(); PAGE_SIZE];
        // SAFETY: `read_into_buffer` will only write to uninitialized memory.
        let bytes_read = read_into_buffer(&self.file, self.len() as FileSize, offset, unsafe {
            slice::from_raw_parts_mut(buf.as_mut_ptr() as *mut u8, buf.len())
        })
        .ok()?;
        // SAFETY: we only read the initialized portion.
        let valid_bytes =
            ValidSlice(unsafe { slice::from_raw_parts(buf.as_ptr() as *const u8, bytes_read) });
        let (meta, next) = Self::get_type::<StoredMeta>(valid_bytes, 0)?;
        let (account_meta, next) = Self::get_type::<AccountMeta>(valid_bytes, next)?;
        let (_hash, next) = Self::get_type::<ObsoleteAccountHash>(valid_bytes, next)?;
        let data_len = meta.data_len;
        let remaining_bytes_for_data = bytes_read - next;
        Some(if remaining_bytes_for_data >= data_len as usize {
            // we already read enough data to load this account
            let (data, next) = Self::get_slice(valid_bytes, next, meta.data_len as usize)?;
            let stored_size = next;
            let account = StoredAccountMeta {
                meta,
                account_meta,
                data,
                offset,
                stored_size,
            };
            callback(account)
        } else {
            // not enough was read from file to get `data`
            assert!(data_len <= MAX_PERMITTED_DATA_LENGTH, "{data_len}");
            let mut data: Box<[MaybeUninit<u8>]> = Box::new_uninit_slice(data_len as usize);
            // instead, we could piece together what we already read here. Maybe we just needed 1 more byte.
            // Note here `next` is a 0-based offset from the beginning of this account.
            // SAFETY: `read_into_buffer` will only write to uninitialized memory.
            let bytes_read = read_into_buffer(
                &self.file,
                self.len() as FileSize,
                offset + next as FileOffset,
                unsafe {
                    slice::from_raw_parts_mut(data.as_mut_ptr() as *mut u8, data_len as usize)
                },
            )
            .ok()?;
            if bytes_read < data_len as usize {
                // eof or otherwise couldn't read all the data
                return None;
            }
            // SAFETY: we've just checked that `bytes_read` is at least `data_len`.
            let data = unsafe { data.assume_init() };
            let stored_size = Self::calculate_stored_size(data_len as usize);
            let account = StoredAccountMeta {
                meta,
                account_meta,
                data: &data[..],
                offset,
                stored_size,
            };
            callback(account)
        })
    }

    /// calls `callback` with the stored account fixed portion for the account at `offset`.
    /// Returns None if the record is invalid.
    fn get_stored_account_no_data_callback<Ret>(
        &self,
        offset: FileOffset,
        mut callback: impl for<'local> FnMut(StoredAccountNoData<'local>) -> Ret,
    ) -> Option<Ret> {
        let mut buf = [MaybeUninit::<u8>::uninit(); STORE_META_OVERHEAD];
        // SAFETY: `read_into_buffer` will only write to uninitialized memory.
        let bytes_read = read_into_buffer(&self.file, self.len() as FileSize, offset, unsafe {
            slice::from_raw_parts_mut(buf.as_mut_ptr() as *mut u8, buf.len())
        })
        .ok()?;
        // SAFETY: we only read the initialized portion.
        let valid_bytes =
            ValidSlice(unsafe { slice::from_raw_parts(buf.as_ptr() as *const u8, bytes_read) });
        let (meta, next) = Self::get_type::<StoredMeta>(valid_bytes, 0)?;
        let (account_meta, _) = Self::get_type::<AccountMeta>(valid_bytes, next)?;
        // Guard against a corrupt `data_len`: account data cannot exceed `MAX_PERMITTED_DATA_LENGTH`
        // and the record does not extend past the written portion of the file.
        assert!(
            meta.data_len <= MAX_PERMITTED_DATA_LENGTH,
            "{}",
            meta.data_len
        );
        let unaligned_stored_size =
            Self::calculate_unaligned_stored_size_checked(meta.data_len as usize)?;
        if offset.checked_add(unaligned_stored_size as FileOffset)? > self.len() as FileOffset {
            return None;
        }

        Some(callback(StoredAccountNoData {
            meta,
            account_meta,
            offset,
        }))
    }

    /// return an `AccountSharedData` for an account at `logical_offset`.
    /// This fn can efficiently return exactly what is needed by a caller.
    /// This is on the critical path of tx processing for accounts not in the read or write caches.
    ///
    /// `load_filter` is a predicate that determines if the account should be loaded in full.
    /// The parameters are lamports, owner, and data length.
    ///
    /// Returns:
    /// * None if there is an error reading the account.
    /// * Some(None) if `load_filter` returns false.
    /// * Some(Some(account)) otherwise.
    pub fn get_account_shared_data_if(
        &self,
        logical_offset: LogicalOffset,
        load_filter: impl FnOnce(u64, &Pubkey, usize) -> bool,
    ) -> Option<Option<AccountSharedData>> {
        let mut buffer = MetaEntryBuffer::new();
        let from_meta_entry = self.read_account_from_meta_entry(logical_offset, &mut buffer)?;
        if !from_meta_entry.passes_load_filter(load_filter) {
            return Some(None);
        }
        Some(Some(match from_meta_entry {
            AccountFromMetaEntry::Complete { account_meta, data } => {
                account_meta.into_account_shared_data(data.to_vec())
            }
            AccountFromMetaEntry::Partial {
                account_meta,
                data_offset,
                data_len,
                ..
            } => self.read_account_data(account_meta, data_offset, data_len)?,
        }))
    }

    /// Reads and parses the meta entry of the account at `logical_offset`, into `buffer`
    fn read_account_from_meta_entry<'a>(
        &self,
        logical_offset: LogicalOffset,
        buffer: &'a mut MetaEntryBuffer,
    ) -> Option<AccountFromMetaEntry<'a>> {
        let offset = file_offset_from_logical(logical_offset);
        let bytes = self.read_meta_entry_bytes(offset, buffer)?;
        self.account_from_meta_entry(offset, bytes)
    }

    /// Parses the account at file `offset` from `bytes`, read at `offset` by
    /// `read_meta_entry_bytes()`: the account, or the read of the rest of its data. `None` if that
    /// data runs past the end of the accounts. Panics if `bytes` is not aligned, as
    /// `MetaEntryBuffer` is, since the meta entry's fields are read in place.
    pub(crate) fn account_from_meta_entry<'a>(
        &self,
        offset: FileOffset,
        bytes: &'a [u8],
    ) -> Option<AccountFromMetaEntry<'a>> {
        assert!(
            bytes.as_ptr().cast::<StoredMeta>().is_aligned(),
            "meta entry bytes must be aligned",
        );
        let valid_bytes = ValidSlice(bytes);
        let (meta, next) = Self::get_type::<StoredMeta>(valid_bytes, 0)?;
        let (account_meta, next) = Self::get_type::<AccountMeta>(valid_bytes, next)?;
        let (_hash, next) = Self::get_type::<ObsoleteAccountHash>(valid_bytes, next)?;
        let data_len = meta.data_len;
        let remaining_bytes_for_data = bytes.len() - next;
        let account_meta = AccountMetaOwned {
            lamports: account_meta.lamports,
            owner: account_meta.owner,
            executable: account_meta.executable,
            rent_epoch: account_meta.rent_epoch,
        };
        Some(if remaining_bytes_for_data >= data_len as usize {
            // we already read enough data to load this account
            let (data, _) = Self::get_slice(valid_bytes, next, data_len as usize)?;
            AccountFromMetaEntry::Complete { account_meta, data }
        } else {
            // not enough was read from file to get `data`
            assert!(data_len <= MAX_PERMITTED_DATA_LENGTH, "{data_len}");
            // Note here `next` is a 0-based offset from the beginning of this account.
            let data_offset = offset + next as FileOffset;
            if data_offset.saturating_add(data_len) > self.len() as FileOffset {
                return None;
            }
            AccountFromMetaEntry::Partial {
                address: meta.pubkey,
                account_meta,
                data_offset,
                data_len: data_len as usize,
            }
        })
    }

    /// Reads the account's `data_len` bytes of data at `data_offset`, and returns the account with it
    fn read_account_data(
        &self,
        account_meta: AccountMetaOwned,
        data_offset: FileSize,
        data_len: usize,
    ) -> Option<AccountSharedData> {
        let mut data = Vec::with_capacity(data_len);
        let slice = data.spare_capacity_mut();
        // SAFETY: `read_into_buffer` will only write to uninitialized memory.
        let bytes_read =
            read_into_buffer(&self.file, self.len() as FileSize, data_offset, unsafe {
                slice::from_raw_parts_mut(slice.as_mut_ptr() as *mut u8, data_len)
            })
            .ok()?;
        if bytes_read < data_len {
            // eof or otherwise couldn't read all the data
            return None;
        }
        // SAFETY: we've just checked that `bytes_read` is at least `data_len`.
        unsafe { data.set_len(data_len) };
        Some(account_meta.into_account_shared_data(data))
    }

    /// Reads the meta entry at file `offset` into `buffer`, and returns the bytes read: up to a
    /// page, and not past `len()`
    fn read_meta_entry_bytes<'a>(
        &self,
        offset: FileOffset,
        buffer: &'a mut MetaEntryBuffer,
    ) -> Option<&'a [u8]> {
        // SAFETY: `read_into_buffer` will only write to uninitialized memory.
        let buffer_bytes = unsafe { buffer.bytes_mut(PAGE_SIZE) };
        let bytes_read =
            read_into_buffer(&self.file, self.len() as FileSize, offset, buffer_bytes).ok()?;
        Some(&buffer_bytes[..bytes_read])
    }

    /// Returns the path to the file where the data is stored
    pub fn path(&self) -> &Path {
        self.path.as_path()
    }

    /// help with the math of offsets when navigating the on-disk layout in an AppendVec.
    /// data is at the end of each account and is variable sized
    /// the next account is then aligned on a 64 bit boundary.
    /// With these helpers, we can skip over reading some of the data depending on what the caller wants.
    ///
    /// *Safety* - The caller must ensure that the `stored_meta.data_len` won't overflow the calculation.
    fn next_account_offset(start_offset: FileOffset, stored_meta: &StoredMeta) -> AccountOffsets {
        let stored_size_unaligned = STORE_META_OVERHEAD
            .checked_add(stored_meta.data_len as usize)
            .expect("stored size cannot overflow");
        let offset_to_end_of_data = start_offset + stored_size_unaligned as FileOffset;

        AccountOffsets {
            offset_to_end_of_data,
        }
    }

    /// Iterate over all accounts and call `callback` with each account.
    ///
    /// `callback` parameters:
    /// * LogicalOffset: the logical offset of this account
    /// * StoredAccountInfoWithoutData: the account itself, without account data
    ///
    /// The callback-returned `ControlFlow` indicates if the scan should continue or break.
    ///
    /// Note that account data is not read/passed to the callback.
    pub fn scan_accounts_without_data(
        &self,
        mut callback: impl for<'local> FnMut(
            LogicalOffset,
            StoredAccountInfoWithoutData<'local>,
        ) -> ControlFlow<()>,
    ) -> Result<()> {
        self.scan_stored_accounts_no_data(|stored_account| {
            // SAFETY: The offset in stored_account_meta is required to be a valid/aligned offset
            // for an AppendVec entry/account, thus it is also a valid logical offset.
            let logical_offset = logical_offset_from_file(stored_account.offset()).unwrap();
            let account = StoredAccountInfoWithoutData {
                pubkey: stored_account.pubkey(),
                lamports: stored_account.lamports(),
                owner: stored_account.owner(),
                data_len: stored_account.data_len() as usize,
                executable: stored_account.executable(),
                rent_epoch: stored_account.rent_epoch(),
            };
            callback(logical_offset, account)
        })
    }

    /// Iterate over all accounts in the file already activated on `reader` (possibly a different
    /// fd, e.g. direct-io, than this AppendVec's own) and call `callback` with each.
    ///
    /// `callback` parameters:
    /// * LogicalOffset: the logical offset of this account
    /// * StoredAccountInfo: the account itself, with account data
    ///
    /// The callback-returned `ControlFlow` indicates if the scan should continue or break.
    /// After an early exit, callers must reset `reader` before starting another scan.
    ///
    /// Prefer scan_accounts_without_data() when account data is not needed,
    /// as it can potentially read less and be faster.
    pub(crate) fn scan_accounts_with<'a>(
        &'a self,
        reader: &mut impl RequiredLenBufFileRead<'a>,
        mut callback: impl for<'local> FnMut(
            LogicalOffset,
            StoredAccountInfo<'local>,
        ) -> ControlFlow<()>,
    ) -> Result<()> {
        Self::scan_accounts_stored_meta_with(reader, |stored_account_meta| {
            // SAFETY: The offset in stored_account_meta is required to be a valid/aligned offset
            // for an AppendVec entry/account, thus it is also a valid logical offset.
            let logical_offset = logical_offset_from_file(stored_account_meta.offset()).unwrap();
            callback(logical_offset, stored_account_from(stored_account_meta))
        })
    }

    /// Iterate over all accounts on `reader` and call `callback` with each.
    ///
    /// `callback` parameters:
    /// * StoredAccountInfo: the account itself, with account data
    ///
    /// The callback-returned `ControlFlow` indicates if the scan should continue or break.
    /// After an early exit, callers must reset `reader` before starting another scan.
    pub(crate) fn scan_reader<'a>(
        reader: &mut impl RequiredLenBufFileRead<'a>,
        mut callback: impl for<'local> FnMut(StoredAccountInfo<'local>) -> ControlFlow<()>,
    ) -> Result<()> {
        Self::scan_accounts_stored_meta_with(reader, |stored_account_meta| {
            callback(stored_account_from(stored_account_meta))
        })
    }

    /// Iterate over all accounts and call `callback` with each account.
    ///
    /// Prefer scan_accounts() when possible, as it does not contain file format
    /// implementation details, and thus potentially can read less and be faster.
    #[cfg(feature = "dev-context-only-utils")]
    fn scan_accounts_stored_meta<'a>(
        &'a self,
        callback: impl for<'local> FnMut(StoredAccountMeta<'local>) -> ControlFlow<()>,
    ) -> Result<()> {
        let mut reader = crate::accounts_file::new_scan_accounts_reader();
        reader.set_file(&self.file, self.len() as FileSize)?;
        Self::scan_accounts_stored_meta_with(&mut reader, callback)
    }

    /// See [`scan_accounts_stored_meta`] for documentation.
    ///
    /// This fn does not call `FileBufRead::set_file()` first, before scanning.
    /// The *caller* is responsible for setting the file.
    fn scan_accounts_stored_meta_with<'a>(
        reader: &mut impl RequiredLenBufFileRead<'a>,
        mut callback: impl for<'local> FnMut(StoredAccountMeta<'local>) -> ControlFlow<()>,
    ) -> Result<()> {
        let mut min_buf_len = STORE_META_OVERHEAD;
        loop {
            let offset = reader.get_file_offset();
            let bytes = match reader.fill_buf_required(min_buf_len) {
                Ok([]) => break,
                Ok(bytes) => ValidSlice::new(bytes),
                Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => break,
                Err(err) => return Err(AppendVecError::Io(err)),
            };

            let (meta, next) = Self::get_type::<StoredMeta>(bytes, 0).unwrap();
            let (account_meta, next) = Self::get_type::<AccountMeta>(bytes, next).unwrap();
            if account_meta.lamports == 0 && meta.pubkey == Pubkey::default() {
                // we passed the last useful account
                break;
            }
            let (_hash, next) = Self::get_type::<ObsoleteAccountHash>(bytes, next).unwrap();
            let data_len = meta.data_len as usize;
            let leftover = bytes.len() - next;
            if leftover >= data_len {
                // we already read enough data to load this account
                let data = &bytes.0[next..(next + data_len)];
                let stored_size = Self::calculate_stored_size(data_len);
                let account = StoredAccountMeta {
                    meta,
                    account_meta,
                    data,
                    offset,
                    stored_size,
                };
                let control_flow = callback(account);
                if control_flow.is_break() {
                    break;
                }
                reader.consume_or_skip(stored_size);
                // restore default required buffer size
                min_buf_len = STORE_META_OVERHEAD;
            } else {
                // repeat loop with required buffer size holding whole account data
                min_buf_len = STORE_META_OVERHEAD + data_len;
            }
        }
        Ok(())
    }

    /// Scans accounts with StoredAccountMeta
    ///
    /// Only intended to be called by agave-store-tool.
    /// Refer to `scan_accounts_stored_meta` for further documentation.
    #[cfg(feature = "dev-context-only-utils")]
    pub fn scan_accounts_stored_meta_for_store_tool(
        &self,
        callback: impl for<'local> FnMut(StoredAccountMeta<'local>) -> ControlFlow<()>,
    ) -> Result<()> {
        self.scan_accounts_stored_meta(callback)
    }

    /// Returns the number of bytes required to store an account with the passed in `data_len`.
    ///
    /// This includes:
    /// - the fixed-size per-account metadata
    /// - possible alignment padding bytes before the next account
    #[inline(always)]
    pub fn calculate_stored_size(data_len: usize) -> usize {
        u64_align!(STORE_META_OVERHEAD + data_len)
    }

    /// Checked, unaligned variant of [`calculate_stored_size`].
    #[inline(always)]
    pub fn calculate_unaligned_stored_size_checked(data_len: usize) -> Option<usize> {
        STORE_META_OVERHEAD.checked_add(data_len)
    }

    /// Returns the account data size for each account in `offsets`.
    pub(crate) fn get_account_data_lens(
        &self,
        logical_offsets: impl IntoIterator<Item = LogicalOffset, IntoIter: ExactSizeIterator>,
    ) -> Vec<usize> {
        // self.len() is an atomic load, so only do it once
        let self_len = self.len();
        let logical_offsets = logical_offsets.into_iter();
        let mut account_sizes = Vec::with_capacity(logical_offsets.len());
        let mut buffer = [MaybeUninit::<u8>::uninit(); mem::size_of::<StoredMeta>()];
        for logical_offset in logical_offsets {
            let offset = file_offset_from_logical(logical_offset);
            // SAFETY: `read_into_buffer` will only write to uninitialized memory.
            let Some(bytes_read) =
                read_into_buffer(&self.file, self_len as FileSize, offset, unsafe {
                    slice::from_raw_parts_mut(
                        buffer.as_mut_ptr() as *mut u8,
                        mem::size_of::<StoredMeta>(),
                    )
                })
                .ok()
            else {
                break;
            };
            // SAFETY: we only read the initialized portion.
            let bytes = ValidSlice(unsafe {
                slice::from_raw_parts(buffer.as_ptr() as *const u8, bytes_read)
            });
            let Some((stored_meta, _)) = Self::get_type::<StoredMeta>(bytes, 0) else {
                break;
            };
            let next = Self::next_account_offset(offset, stored_meta);
            if next.offset_to_end_of_data > self_len as FileOffset {
                // data doesn't fit, so don't include
                break;
            }
            account_sizes.push(stored_meta.data_len as usize);
        }
        account_sizes
    }

    /// iterate over all pubkeys and call `callback`.
    /// no references have to be maintained/returned from an iterator function.
    /// This fn can operate on a batch of data at once.
    pub fn scan_pubkeys(&self, mut callback: impl FnMut(&Pubkey)) -> Result<()> {
        self.scan_stored_accounts_no_data(|account| {
            callback(account.pubkey());
            ControlFlow::Continue(())
        })
    }

    /// Iterate over all accounts and call `callback` with the fixed sized portion of each account.
    fn scan_stored_accounts_no_data(
        &self,
        mut callback: impl FnMut(StoredAccountNoData) -> ControlFlow<()>,
    ) -> Result<()> {
        let self_len = self.len();
        // Heuristic observed in benchmarking that maintains a reasonable balance between syscalls and data waste
        const BUFFER_SIZE: usize = PAGE_SIZE * 4;
        let mut reader =
            BufferedReader::<BUFFER_SIZE>::new().with_file(&self.file, self_len as FileSize);
        const REQUIRED_READ_LEN: usize =
            mem::size_of::<StoredMeta>() + mem::size_of::<AccountMeta>();
        loop {
            let offset = reader.get_file_offset();
            let bytes = match reader.fill_buf_required(REQUIRED_READ_LEN) {
                Ok([]) => break,
                Ok(bytes) => ValidSlice::new(bytes),
                Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => break,
                Err(err) => return Err(AppendVecError::Io(err)),
            };
            let (stored_meta, next) = Self::get_type::<StoredMeta>(bytes, 0).unwrap();
            let (account_meta, _) = Self::get_type::<AccountMeta>(bytes, next).unwrap();
            if account_meta.lamports == 0 && stored_meta.pubkey == Pubkey::default() {
                // we passed the last useful account
                break;
            }
            let Some(unaligned_stored_size) =
                Self::calculate_unaligned_stored_size_checked(stored_meta.data_len as usize)
            else {
                break;
            };
            if offset + unaligned_stored_size as FileOffset > self_len as FileOffset {
                break;
            }
            let stored_size = u64_align!(unaligned_stored_size);
            let control_flow = callback(StoredAccountNoData {
                meta: stored_meta,
                account_meta,
                offset,
            });
            if control_flow.is_break() {
                break;
            }
            reader.consume_or_skip(stored_size);
        }
        Ok(())
    }

    /// Copy each account metadata, account and hash to the internal buffer.
    /// If there is no room to write the first entry, None is returned.
    /// Otherwise, returns the starting offset of each account metadata.
    /// Plus, the final return value is the offset where the next entry would be appended.
    /// So, return.len() is 1 + (number of accounts written)
    /// Once all accounts are appended, the internal `current_len` is updated
    /// and will be available to other threads.
    pub fn append_accounts<'a>(
        &self,
        accounts: &impl StorableAccounts<'a>,
    ) -> Option<StoredAccountsInfo> {
        let _lock = self.read_write_state.append_guard();
        let mut offset = align_offset(self.len() as FileOffset);
        // Appends require the appender to control the file cursor. Reads use positional I/O, so
        // they leave the cursor untouched.
        (&self.file)
            .seek(SeekFrom::Start(offset))
            .expect("must seek to the end of append_vec data");
        let buffer_capacity = self
            .file_size
            .saturating_sub(offset)
            .min(APPEND_BUFFER_CAPACITY as FileSize);
        let mut appender = AppendVecAccountWriter::new(BufWriter::with_capacity(
            buffer_capacity as usize,
            &self.file,
        ));
        let len = accounts.len();
        // Here we have `len` number of accounts.  The +1 extra capacity
        // is for storing the aligned offset of the last-plus-one entry,
        // which is used to compute the size of the last stored account.
        let offsets_len = len + 1;
        let mut offsets = Vec::with_capacity(offsets_len);
        for i in 0..len {
            let appended = accounts.account_default_if_zero_lamport(i, |account| {
                let stored_size = Self::calculate_stored_size(account.data().len()) as FileOffset;
                if offset + stored_size > self.file_size {
                    return false;
                }
                appender
                    .write_account(&StoredAccountInfo {
                        pubkey: account.pubkey(),
                        lamports: account.lamports(),
                        owner: account.owner(),
                        data: account.data(),
                        executable: account.executable(),
                        rent_epoch: account.rent_epoch(),
                    })
                    .expect("must append data to append_vec");
                offsets.push(offset);
                offset += stored_size;
                true
            });
            if !appended {
                break;
            }
        }

        // Readers must see the appended data before it's included in `current_len`
        appender.flush().expect("must flush data to append_vec");
        self.current_len.store(offset as usize, Ordering::Release);

        if !offsets.is_empty() {
            // If we've actually written to the AppendVec, make sure we mark it as dirty.
            // This ensures we properly flush it later.
            let was_dirty = self.is_dirty.swap(true, Ordering::AcqRel);
            if !was_dirty {
                APPEND_VEC_STATS.files_dirty.fetch_add(1, Ordering::Relaxed);
            }
        }

        (!offsets.is_empty()).then(|| {
            // The last entry in the offsets needs to be the u64 aligned `offset`, because that's
            // where the *next* entry will begin to be stored.
            // This is used to compute the size of the last stored account; make sure to remove
            // it afterwards!
            offsets.push(align_offset(offset));
            let size = offsets
                .windows(2)
                .map(|offset| (offset[1] - offset[0]) as usize)
                .sum();
            offsets.pop();
            let logical_offsets = offsets
                .into_iter()
                .map(logical_offset_from_file)
                .collect::<Option<Vec<_>>>()
                // SAFETY: The written offsets are required to be valid/aligned offsets for
                // an AppendVec entry/account, thus they are also valid logical offsets.
                .unwrap();

            StoredAccountsInfo {
                offsets: logical_offsets,
                size,
            }
        })
    }

    pub(crate) fn file(&self) -> &File {
        &self.file
    }
}

/// Returns FileOffset from logical `offset`.
pub fn file_offset_from_logical(logical_offset: LogicalOffset) -> FileOffset {
    FileOffset::from(logical_offset) << APPEND_VEC_OFFSET_ALIGNMENT_LOG2
}

/// Returns LogicalOffset from file `offset`.
pub fn logical_offset_from_file(file_offset: FileOffset) -> Option<LogicalOffset> {
    if !file_offset.is_multiple_of(FileOffset::from(APPEND_VEC_OFFSET_ALIGNMENT)) {
        return None;
    }
    let logical_offset = file_offset >> APPEND_VEC_OFFSET_ALIGNMENT_LOG2;
    if logical_offset > MAX_LOGICAL_OFFSET as FileOffset {
        return None;
    }
    Some(logical_offset as LogicalOffset)
}

/// Returns `x` aligned to the next APPEND_VEC_OFFSET_ALIGNMENT, for use as a file offset.
#[inline]
fn align_offset(x: FileOffset) -> FileOffset {
    x.next_multiple_of(FileOffset::from(APPEND_VEC_OFFSET_ALIGNMENT))
}

/// The per-account hash, stored in the AppendVec.
///
/// This field is now obsolete, but it still lives in the file format.
#[derive(Debug)]
struct ObsoleteAccountHash(#[expect(dead_code)] [u8; 32]);

/// Writes accounts in AppendVec format to a Writer.
pub(crate) struct AppendVecAccountWriter<W> {
    output: W,
}

impl<W: io::Write> AppendVecAccountWriter<W> {
    pub(crate) fn new(output: W) -> Self {
        Self { output }
    }

    pub(crate) fn flush(&mut self) -> io::Result<()> {
        self.output.flush()
    }

    /// Writes `account`, including its alignment padding.
    pub(crate) fn write_account(&mut self, account: &StoredAccountInfo<'_>) -> io::Result<()> {
        const DATA_LEN_RANGE: Range<usize> = const {
            let start = offset_of!(StoredMeta, data_len);
            Range {
                start,
                end: start + size_of::<u64>(),
            }
        };
        const PUBKEY_RANGE: Range<usize> = const {
            let start = offset_of!(StoredMeta, pubkey);
            Range {
                start,
                end: start + size_of::<Pubkey>(),
            }
        };
        const STORED_META_SIZE: usize = size_of::<StoredMeta>();
        const LAMPORTS_RANGE: Range<usize> = const {
            let start = STORED_META_SIZE + offset_of!(AccountMeta, lamports);
            Range {
                start,
                end: start + size_of::<u64>(),
            }
        };
        const RENT_EPOCH_RANGE: Range<usize> = const {
            let start = STORED_META_SIZE + offset_of!(AccountMeta, rent_epoch);
            Range {
                start,
                end: start + size_of::<u64>(),
            }
        };
        const OWNER_RANGE: Range<usize> = const {
            let start = STORED_META_SIZE + offset_of!(AccountMeta, owner);
            Range {
                start,
                end: start + size_of::<Pubkey>(),
            }
        };
        const EXECUTABLE_OFFSET: usize = STORED_META_SIZE + offset_of!(AccountMeta, executable);

        // zero-initialize the whole StoredMeta/AccountMeta to handle the unused fields
        let mut meta_buf = [0u8; STORE_META_OVERHEAD];

        meta_buf[DATA_LEN_RANGE].copy_from_slice(&(account.data.len() as u64).to_le_bytes());
        meta_buf[PUBKEY_RANGE].copy_from_slice(account.pubkey.as_ref());
        meta_buf[LAMPORTS_RANGE].copy_from_slice(&account.lamports.to_le_bytes());
        meta_buf[RENT_EPOCH_RANGE].copy_from_slice(&account.rent_epoch.to_le_bytes());
        meta_buf[OWNER_RANGE].copy_from_slice(account.owner.as_ref());
        meta_buf[EXECUTABLE_OFFSET] = u8::from(account.executable);

        self.output.write_all(&meta_buf)?;
        self.output.write_all(account.data)?;

        // all accounts in an append vec are padded for alignment
        let unaligned_stored_size =
            // SAFETY: account is <= 10 MiB, so cannot overflow
            AppendVec::calculate_unaligned_stored_size_checked(account.data.len()).unwrap();
        let stored_size = AppendVec::calculate_stored_size(account.data.len());
        self.output.write_all(
            &[0; APPEND_VEC_OFFSET_ALIGNMENT as usize][..stored_size - unaligned_stored_size],
        )
    }
}

/// Helper fn to return a StoredAccountInfo from a StoredAccountMeta.
fn stored_account_from<'a>(stored_account_meta: StoredAccountMeta<'a>) -> StoredAccountInfo<'a> {
    StoredAccountInfo {
        pubkey: stored_account_meta.pubkey(),
        lamports: stored_account_meta.lamports(),
        owner: &stored_account_meta.account_meta.owner,
        data: stored_account_meta.data(),
        executable: stored_account_meta.executable(),
        rent_epoch: stored_account_meta.rent_epoch(),
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::utils::create_account_shared_data,
        rand::{prelude::*, rng},
        rand_chacha::ChaChaRng,
        solana_account::{AccountSharedData, WritableAccount, accounts_equal},
        solana_clock::Slot,
        std::{
            assert_matches,
            io::{Seek as _, SeekFrom, Write as _},
            iter,
            mem::ManuallyDrop,
            ptr,
        },
        tempfile::TempDir,
        test_case::test_case,
    };

    impl AppendVec {
        fn new_from_file(path: impl Into<PathBuf>, current_len: usize) -> Result<(Self, usize)> {
            let file_info = FileInfo::new_from_path(path)?;
            let new = Self::new_from_file_info_unchecked(file_info, current_len)?;

            let num_accounts = new.sanitize_layout_and_length()?;
            Ok((new, num_accounts))
        }

        /// Checks that all accounts layout is correct and returns the number of accounts.
        fn sanitize_layout_and_length(&self) -> Result<usize> {
            // This discards allocated accounts immediately after check at each loop iteration.
            //
            // This code should not reuse AppendVec.accounts() method as the current form or
            // extend it to be reused here because it would allow attackers to accumulate
            // some measurable amount of memory needlessly.
            let mut num_accounts = 0;
            let mut matches = true;
            let mut last_offset = 0;
            self.scan_stored_accounts_no_data(|account| {
                if !account.sanitize() {
                    matches = false;
                    return ControlFlow::Break(());
                }
                last_offset = account.offset() + account.stored_size() as FileOffset;
                num_accounts += 1;
                ControlFlow::Continue(())
            })?;
            let aligned_current_len = u64_align!(self.current_len.load(Ordering::Acquire));

            if !matches || last_offset != aligned_current_len as FileOffset {
                return Err(AppendVecError::IncorrectLayout(self.path.clone()));
            }

            Ok(num_accounts)
        }

        fn get_account_test(
            &self,
            logical_offset: LogicalOffset,
        ) -> Option<(Pubkey, solana_account::AccountSharedData)> {
            let data_len = self.get_account_data_lens([logical_offset]);
            let sizes: usize = data_len
                .iter()
                .map(|len| AppendVec::calculate_stored_size(*len))
                .sum();
            let offset = file_offset_from_logical(logical_offset);
            let result = self.get_stored_account_meta_callback(offset, |r_callback| {
                let r2 = self
                    .get_account_shared_data_if(logical_offset, |_, _, _| true)
                    .unwrap();
                assert!(solana_account::accounts_equal(
                    &r_callback,
                    r2.as_ref().unwrap()
                ));
                assert_eq!(sizes, r_callback.stored_size());
                let pubkey = r_callback.meta.pubkey;
                Some((pubkey, create_account_shared_data(&r_callback)))
            });
            if result.is_none() {
                assert!(
                    self.get_stored_account_meta_callback(offset, |_| {})
                        .is_none()
                );
                assert!(
                    self.get_account_shared_data_if(logical_offset, |_, _, _| true)
                        .is_none()
                );
                // it has different rules for checking len and returning None
                assert_eq!(sizes, 0);
            }
            result.flatten()
        }

        fn append_account_test(&self, data: &(Pubkey, AccountSharedData)) -> Option<LogicalOffset> {
            let slot_ignored = Slot::MAX;
            let accounts = [(&data.0, &data.1)];
            let slice = &accounts[..];
            let storable_accounts = (slot_ignored, slice);

            self.append_accounts(&storable_accounts)
                .map(|res| res.offsets[0])
        }
    }

    // Hash is [u8; 32], which has no alignment
    static_assertions::assert_eq_align!(u64, StoredMeta, AccountMeta);

    // Offset of the first account's `data_len` field.
    const ACCOUNT_0_DATA_LEN_OFFSET: u64 = offset_of!(StoredMeta, data_len) as u64;

    /// return a test account.
    /// Note that `sample`=0 returns a fully default account with a default pubkey.
    fn create_test_account(sample: usize) -> (Pubkey, AccountSharedData) {
        let data_len = sample % 256;
        let account = AccountSharedData::new_with_data(
            sample as u64,
            vec![data_len as u8; data_len],
            &Pubkey::default(),
        );
        (Pubkey::default(), account)
    }

    #[test]
    #[should_panic(expected = "FileSizeTooSmall(0)")]
    fn test_append_vec_new_bad_size() {
        let _av = AppendVec::new("never_used", 0);
    }

    #[test]
    fn test_append_vec_new_from_file_bad_size() {
        let temp_dir = TempDir::new().unwrap();
        let path = temp_dir.path().join("append_vec");

        let _data = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .expect("create a test file");

        let result = AppendVec::new_from_file(path, 0);
        assert_matches!(result, Err(ref message) if message.to_string().contains("too small file size 0 for AppendVec"));
    }

    #[test]
    fn test_append_vec_sanitize_len_and_size_too_small() {
        const LEN: usize = 0;
        const SIZE: usize = 0;
        let result = AppendVec::sanitize_len_and_size(LEN, SIZE);
        assert_matches!(result, Err(ref message) if message.to_string().contains("too small file size 0 for AppendVec"));
    }

    #[test]
    fn test_append_vec_sanitize_len_and_size_maximum() {
        const LEN: usize = 0;
        const SIZE: usize = 16 * 1024 * 1024 * 1024;
        let result = AppendVec::sanitize_len_and_size(LEN, SIZE);
        assert_matches!(result, Ok(_));
    }

    #[test]
    fn test_append_vec_sanitize_len_and_size_too_large() {
        const LEN: usize = 0;
        const SIZE: usize = 16 * 1024 * 1024 * 1024 + 1;
        let result = AppendVec::sanitize_len_and_size(LEN, SIZE);
        assert_matches!(result, Err(ref message) if message.to_string().contains("too large file size 17179869185 for AppendVec"));
    }

    #[test]
    fn test_append_vec_sanitize_len_and_size_full_and_same_as_current_len() {
        const LEN: usize = 1024 * 1024;
        const SIZE: usize = 1024 * 1024;
        let result = AppendVec::sanitize_len_and_size(LEN, SIZE);
        assert_matches!(result, Ok(_));
    }

    #[test]
    fn test_append_vec_sanitize_len_and_size_larger_current_len() {
        const LEN: usize = 1024 * 1024 + 1;
        const SIZE: usize = 1024 * 1024;
        let result = AppendVec::sanitize_len_and_size(LEN, SIZE);
        assert_matches!(result, Err(ref message) if message.to_string().contains("is larger than file size (1048576)"));
    }

    #[test]
    fn test_append_vec_one() {
        let temp_dir = TempDir::new().unwrap();
        let path = temp_dir.path().join("append_vec");
        let av = AppendVec::new(&path, 1024 * 1024);
        let account = create_test_account(0);
        let index = av.append_account_test(&account).unwrap();
        assert_eq!(av.get_account_test(index).unwrap(), account);
        truncate_and_test(av, index);
    }

    /// truncate `av` and make sure that we fail to get an account. This verifies that the eof
    /// code is working correctly.
    fn truncate_and_test(av: AppendVec, index: LogicalOffset) {
        // truncate the hash, 1 byte at a time
        let hash_size = std::mem::size_of::<ObsoleteAccountHash>();
        for _ in 0..hash_size {
            av.current_len.fetch_sub(1, Ordering::Relaxed);
            assert_eq!(av.get_account_test(index), None);
        }
        // truncate 1 byte into the AccountMeta
        av.current_len.fetch_sub(1, Ordering::Relaxed);
        assert_eq!(av.get_account_test(index), None);
    }

    #[test]
    fn test_append_vec_one_with_data() {
        let temp_dir = TempDir::new().unwrap();
        let path = temp_dir.path().join("append_vec");
        let av = AppendVec::new(&path, 1024 * 1024);
        let data_len = 1;
        let account = create_test_account(data_len);
        let index = av.append_account_test(&account).unwrap();
        assert_eq!(AppendVec::calculate_stored_size(data_len), av.len());
        assert_eq!(av.get_account_test(index).unwrap(), account);
        // drop the alignment padding, so each truncation makes the account 1 byte too short
        av.current_len
            .store(STORE_META_OVERHEAD + data_len, Ordering::Relaxed);
        truncate_and_test(av, index);
    }

    #[test]
    fn test_append_vec_data() {
        let temp_dir = TempDir::new().unwrap();
        let path = temp_dir.path().join("append_vec");
        let av = AppendVec::new(&path, 1024 * 1024);
        let account = create_test_account(5);
        let index = av.append_account_test(&account).unwrap();
        assert_eq!(av.get_account_test(index).unwrap(), account);
        let account1 = create_test_account(6);
        let index1 = av.append_account_test(&account1).unwrap();
        assert_eq!(av.get_account_test(index).unwrap(), account);
        assert_eq!(av.get_account_test(index1).unwrap(), account1);
    }

    impl AppendVec {
        /// return how many accounts in the storage
        fn accounts_count(&self) -> usize {
            let mut count = 0;
            self.scan_stored_accounts_no_data(|_| {
                count += 1;
                ControlFlow::Continue(())
            })
            .expect("must scan accounts storage");
            count
        }
    }

    /// Generate a random append vec with the given number of accounts.
    ///
    /// This provides the accounts and pubkeys used to populate the append vec. As such,
    /// it may be used to test the correctness of reading back the accounts from the append vec.
    ///
    /// It also ensures the following:
    /// - A `MAX_PERMITTED_DATA_LENGTH` and 64KiB account are present. This can be useful for exercising
    ///   implementation details that are sensitive to the size of the account. For example, `scan_accounts_stored_meta`
    ///   will need to use a heap-allocated buffer when the account data size is greater than its stack buffer.
    /// - Accounts have randomized data, lamports, and owner.
    fn rand_exhaustive_append_vec(
        num_accounts: usize,
    ) -> (
        ManuallyDrop<AppendVec>,
        StoredAccountsInfo,
        Vec<(Pubkey, AccountSharedData)>,
        PathBuf,
        TempDir,
    ) {
        let mut rng = rng();
        let mut create_account = |data_len: usize| -> (Pubkey, AccountSharedData) {
            let pubkey = Pubkey::new_from_array(rng.random());
            let owner = Pubkey::new_from_array(rng.random());
            let lamports = rng.random();
            // Ensure we actually have some unique data to compare against when checking correctness
            let data = std::iter::from_fn(|| Some(rng.random::<u8>()))
                .take(data_len)
                .collect::<Vec<_>>();
            let account = AccountSharedData::new_with_data(lamports, data, &owner);
            (pubkey, account)
        };

        let mut test_accounts = Vec::with_capacity(num_accounts);
        let mut file_size = 0;
        let special_file_interval = num_accounts / 8;
        for i in 0..num_accounts {
            let data_len = match i {
                // Create several spread out accounts with varying sizes:
                // for (x / special_file_interval) in 0..7 range
                x if x % special_file_interval == 0 => {
                    // mult increases in 0 to 3 range twice
                    let mult = (x / special_file_interval) % 4;
                    // and data_len goes over 0..MAX_PERMITTED_DATA_LENGTH range also twice
                    mult * (MAX_PERMITTED_DATA_LENGTH as usize) / 3
                }
                // Otherwise use a reasonably small account to avoid long test times
                x => x % 256,
            };
            let account = create_account(data_len);
            let size = AppendVec::calculate_stored_size(account.1.data().len());
            file_size += size;
            test_accounts.push(account);
        }

        let temp_dir = TempDir::new().unwrap();
        let path = temp_dir.path().join("append_vec");
        let av = ManuallyDrop::new(AppendVec::new(&path, file_size));
        let slot = 42;
        let stored_accounts_info = av
            .append_accounts(&(slot, test_accounts.as_slice()))
            .unwrap();
        av.flush().unwrap();
        (av, stored_accounts_info, test_accounts, path, temp_dir)
    }

    /// Test that scanning accounts correctly reads back all accounts that were written.
    #[test]
    fn test_scan_accounts_correctness() {
        let num_accounts = 100;
        let (av_writer, _, test_accounts, path, _temp_dir) =
            rand_exhaustive_append_vec(num_accounts);
        let av_reader = AppendVec::new_from_file(&path, av_writer.len()).unwrap().0;
        for av in [&av_writer, &av_reader] {
            let mut index = 0;
            av.scan_accounts_stored_meta(|v| {
                let (pubkey, account) = &test_accounts[index];
                let recovered = create_account_shared_data(&v);
                assert_eq!(&recovered, account);
                assert_eq!(v.pubkey(), pubkey);
                index += 1;
                ControlFlow::Continue(())
            })
            .expect("must scan accounts storage");
            assert_eq!(index, num_accounts);
        }
        for av in [&av_writer, &av_reader] {
            let mut index = 0;
            av.scan_stored_accounts_no_data(|stored_account| {
                let (pubkey, account) = &test_accounts[index];
                assert_eq!(stored_account.pubkey(), pubkey);
                assert_eq!(stored_account.lamports(), account.lamports());
                assert_eq!(stored_account.owner(), account.owner());
                assert_eq!(stored_account.data_len(), account.data().len() as u64);
                assert_eq!(stored_account.executable(), account.executable());
                assert_eq!(stored_account.rent_epoch(), account.rent_epoch());
                index += 1;
                ControlFlow::Continue(())
            })
            .expect("must scan accounts storage");
            assert_eq!(index, num_accounts);
        }
    }

    /// Test that scanning accounts correctly handles useless accounts.
    #[test]
    fn test_scan_useless_accounts() {
        let num_accounts = 33;
        let num_new_accounts = num_accounts - 2;
        let (av_writer, stored_accounts_info, test_accounts, path, _temp_dir) =
            rand_exhaustive_append_vec(num_accounts);
        let av_current_len = av_writer.len();
        av_writer.flush().unwrap();

        // Rewrite the append vec on disk to mark account at num_new_accounts as
        // useless. This will also "hide" any accounts later in the file.
        let stored_meta_offset =
            file_offset_from_logical(stored_accounts_info.offsets[num_new_accounts]);
        let account_meta_offset = stored_meta_offset + mem::size_of::<StoredMeta>() as FileOffset;
        let new_stored_meta = StoredMeta {
            write_version_obsolete: 0,
            data_len: 0,
            pubkey: Pubkey::default(),
        };
        let new_account_meta = AccountMeta {
            lamports: 0,
            rent_epoch: 0,
            owner: Pubkey::default(),
            executable: false,
        };
        {
            let mut file = OpenOptions::new().write(true).open(&path).unwrap();
            file.seek(SeekFrom::Start(stored_meta_offset)).unwrap();
            let stored_meta_bytes: &[u8] = unsafe {
                slice::from_raw_parts(
                    ptr::from_ref(&new_stored_meta).cast(),
                    mem::size_of::<StoredMeta>(),
                )
            };
            file.write_all(stored_meta_bytes).unwrap();
            file.seek(SeekFrom::Start(account_meta_offset)).unwrap();
            let account_meta_bytes: &[u8] = unsafe {
                slice::from_raw_parts(
                    ptr::from_ref(&new_account_meta).cast(),
                    mem::size_of::<AccountMeta>(),
                )
            };
            file.write_all(account_meta_bytes).unwrap();
            file.flush().unwrap();
        }

        let file_info = FileInfo::new_from_path(&path).unwrap();
        let av_reader = AppendVec::new_from_file_info_unchecked(file_info, av_current_len).unwrap();
        let mut index = 0;
        av_reader
            .scan_accounts_stored_meta(|stored_account| {
                let (pubkey, account) = &test_accounts[index];
                let recovered = create_account_shared_data(&stored_account);
                assert_eq!(stored_account.pubkey(), pubkey);
                assert_eq!(recovered, *account);
                index += 1;
                ControlFlow::Continue(())
            })
            .expect("must scan accounts storage");
        assert_eq!(index, num_new_accounts);
        let mut index = 0;
        av_reader
            .scan_stored_accounts_no_data(|stored_account| {
                let (pubkey, account) = &test_accounts[index];
                assert_eq!(stored_account.pubkey(), pubkey);
                assert_eq!(stored_account.lamports(), account.lamports());
                assert_eq!(stored_account.owner(), account.owner());
                assert_eq!(stored_account.data_len(), account.data().len() as u64);
                assert_eq!(stored_account.executable(), account.executable());
                assert_eq!(stored_account.rent_epoch(), account.rent_epoch());
                index += 1;
                ControlFlow::Continue(())
            })
            .expect("must scan accounts storage");
        assert_eq!(index, num_new_accounts);
    }

    #[test]
    fn test_append_vec_append_many() {
        let temp_dir = TempDir::new().unwrap();
        let path = temp_dir.path().join("append_vec");
        let av = AppendVec::new(&path, 1024 * 1024);
        let size = 1000;
        let mut indexes = vec![];
        let mut sizes = vec![];
        for sample in 0..size {
            // sample + 1 is so sample = 0 won't be used.
            // sample = 0 produces default account with default pubkey
            let account = create_test_account(sample + 1);
            sizes.push(AppendVec::calculate_stored_size(account.1.data().len()));
            let pos = av.append_account_test(&account).unwrap();
            assert_eq!(av.get_account_test(pos).unwrap(), account);
            indexes.push(pos);
            let stored_size = av
                .get_account_data_lens(indexes.iter().copied())
                .iter()
                .map(|len| AppendVec::calculate_stored_size(*len))
                .sum::<usize>();
            assert_eq!(sizes.iter().sum::<usize>(), stored_size);
        }

        for _ in 0..size {
            let sample = rng().random_range(0..indexes.len());
            let account = create_test_account(sample + 1);
            assert_eq!(av.get_account_test(indexes[sample]).unwrap(), account);
        }
        assert_eq!(indexes.len(), size);
        assert_eq!(indexes[0], 0);
        assert_eq!(av.accounts_count(), size);

        let mut sample = 0;
        av.scan_accounts_stored_meta(|v| {
            let account = create_test_account(sample + 1);
            let recovered = create_account_shared_data(&v);
            assert_eq!(recovered, account.1);
            sample += 1;
            ControlFlow::Continue(())
        })
        .expect("must scan accounts storage");
    }

    #[test]
    fn test_new_from_file_crafted_zero_lamport_account() {
        // This test verifies that when we sanitize on load, that we fail sanitizing if we load an account with zero lamports that does not have all default value fields.
        // This test writes an account with zero lamports, but with 3 bytes of data. On load, it asserts that load fails.
        // It used to be possible to use the append vec api to write an account to an append vec with zero lamports, but with non-default values for other account fields.
        // This will no longer be possible. Thus, to implement the write portion of this test would require additional test-only parameters to public apis or otherwise duplicating code paths.
        // So, the sanitizing on load behavior can be tested by capturing [u8] that would be created if such a write was possible (as it used to be).
        // The contents of [u8] written by an append vec cannot easily or reasonably change frequently since it has released a long time.
        /*
            // uncomment this code to generate the invalid append vec that will fail on load
            let file = get_append_vec_path("test_append");
            let path = &file.path;
            let mut av = AppendVec::new(path, true, 256);
            av.set_no_remove_on_drop();

            let pubkey = solana_pubkey::new_rand();
            let owner = Pubkey::default();
            let data_len = 3_u64;
            let account = AccountSharedData::new_with_data(0, b"abc".to_vec(), &owner);
            let stored_meta = StoredMeta {
                write_version: 0,
                pubkey,
                data_len,
            };
            let account_with_meta = (stored_meta, account);
            let index = av.append_account_test(&account_with_meta).unwrap();
            assert_eq!(av.get_account_test(index).unwrap(), account_with_meta);

            av.flush().unwrap();
            let accounts_len = av.len();
            drop(av);
            // read file and log out as [u8]
            use std::fs::File;
            use std::io::BufReader;
            use std::io::Read;
            let f = File::open(path).unwrap();
            let mut reader = BufReader::new(f);
            let mut buffer = Vec::new();
            reader.read_to_end(&mut buffer).unwrap();
            println!("{:?}", buffer);
        */

        // create an invalid append vec file using known bytes
        let temp_dir = TempDir::new().unwrap();
        let path = temp_dir.path().join("append_vec");

        let accounts_len = 139;
        {
            let append_vec_data = [
                0, 0, 0, 0, 0, 0, 0, 0, 3, 0, 0, 0, 0, 0, 0, 0, 192, 118, 150, 1, 185, 209, 118,
                82, 154, 222, 172, 202, 110, 26, 218, 140, 143, 96, 61, 43, 212, 73, 203, 7, 190,
                88, 80, 222, 110, 114, 67, 254, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
                0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
                0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
                0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 97, 98, 99, 0, 0, 0, 0, 0, 0, 0, 0, 0,
                0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
                0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
                0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
                0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            ];

            let f = std::fs::File::create(&path).unwrap();
            let mut writer = std::io::BufWriter::new(f);
            writer.write_all(append_vec_data.as_slice()).unwrap();
        }

        let result = AppendVec::new_from_file(&path, accounts_len);
        assert_matches!(result, Err(ref message) if message.to_string().contains("incorrect layout/length/data"));
    }

    #[test]
    fn test_new_from_file_crafted_data_len() {
        let temp_dir = TempDir::new().unwrap();
        let path = temp_dir.path().join("append_vec");
        let accounts_len = {
            // wrap AppendVec in ManuallyDrop to ensure we do not remove the backing file when dropped
            let av = ManuallyDrop::new(AppendVec::new(&path, 1024 * 1024));

            av.append_account_test(&create_test_account(10)).unwrap();
            av.flush().unwrap();
            av.len()
        };

        // Assert that the file is currently valid.
        {
            let av = ManuallyDrop::new(AppendVec::new_from_file(&path, accounts_len));
            assert!(av.is_ok());
        }

        // Manually manipulate the `data_len` bytes of the first account.
        {
            let crafted_data_len = 1u64;

            let mut file = OpenOptions::new().write(true).open(&path).unwrap();
            file.seek(SeekFrom::Start(ACCOUNT_0_DATA_LEN_OFFSET))
                .unwrap();
            file.write_all(&crafted_data_len.to_ne_bytes()).unwrap();
            file.flush().unwrap();
        }

        let result = AppendVec::new_from_file(&path, accounts_len);
        assert_matches!(result, Err(ref message) if message.to_string().contains("incorrect layout/length/data"));
    }

    #[test]
    fn test_append_vec_flush() {
        let temp_dir = TempDir::new().unwrap();
        let path = temp_dir.path().join("append_vec");
        let accounts_len = {
            // wrap AppendVec in ManuallyDrop to ensure we do not remove the backing file when dropped
            let av = ManuallyDrop::new(AppendVec::new(&path, 1024 * 1024));
            av.append_account_test(&create_test_account(10)).unwrap();
            av.len()
        };

        let (av, num_account) = AppendVec::new_from_file(&path, accounts_len).unwrap();
        av.flush().unwrap();
        assert_eq!(num_account, 1);
    }

    #[test]
    fn test_append_vec_reopen_as_readonly() {
        let temp_dir = TempDir::new().unwrap();
        let path = temp_dir.path().join("append_vec");
        let accounts_len = {
            let av = AppendVec::new(&path, 1024 * 1024);
            av.append_account_test(&create_test_account(10)).unwrap();
            // wrap AppendVec in ManuallyDrop to ensure we do not remove the backing file when dropped
            let ro_av = ManuallyDrop::new(av.reopen_as_readonly_file_io().unwrap().unwrap());
            ro_av.len()
        };

        let (av, _) = AppendVec::new_from_file(&path, accounts_len).unwrap();
        let reopen = av.reopen_as_readonly_file_io().unwrap();
        // The AppendVec is already read-only and backed by file I/O, so re-opening is a no-op.
        assert!(reopen.is_none());
    }

    #[test]
    fn test_new_from_file_too_large_data_len() {
        let temp_dir = TempDir::new().unwrap();
        let path = temp_dir.path().join("append_vec");
        let accounts_len = {
            // wrap AppendVec in ManuallyDrop to ensure we do not remove the backing file when dropped
            let av = ManuallyDrop::new(AppendVec::new(&path, 1024 * 1024));

            av.append_account_test(&create_test_account(10)).unwrap();

            av.flush().unwrap();
            av.len()
        };

        // Assert that the file is currently valid.
        {
            let av = ManuallyDrop::new(AppendVec::new_from_file(&path, accounts_len));
            assert!(av.is_ok());
        }

        // Manually manipulate the `data_len` bytes of the first account.
        {
            let too_large_data_len = u64::MAX;

            let mut file = OpenOptions::new().write(true).open(&path).unwrap();
            file.seek(SeekFrom::Start(ACCOUNT_0_DATA_LEN_OFFSET))
                .unwrap();
            file.write_all(&too_large_data_len.to_ne_bytes()).unwrap();
            file.flush().unwrap();
        }

        let result = AppendVec::new_from_file(&path, accounts_len);
        assert_matches!(result, Err(ref message) if message.to_string().contains("incorrect layout/length/data"));
    }

    #[test]
    fn test_new_from_file_crafted_executable() {
        let temp_dir = TempDir::new().unwrap();
        let path = temp_dir.path().join("append_vec");

        // Write a valid append vec file.
        let accounts_len = {
            // wrap AppendVec in ManuallyDrop to ensure we do not remove the backing file when dropped
            let av = ManuallyDrop::new(AppendVec::new(&path, 1024 * 1024));
            av.append_account_test(&create_test_account(10)).unwrap();
            let offset_1 = {
                let mut executable_account = create_test_account(10);
                executable_account.1.set_executable(true);
                av.append_account_test(&executable_account).unwrap()
            };

            // reload accounts
            // ensure false is 0u8 and true is 1u8 actually
            av.get_stored_account_no_data_callback(file_offset_from_logical(0), |account| {
                assert_eq!(*account.ref_executable_byte(), 0);
            })
            .unwrap();
            av.get_stored_account_no_data_callback(file_offset_from_logical(offset_1), |account| {
                assert_eq!(*account.ref_executable_byte(), 1);
            })
            .unwrap();

            av.flush().unwrap();
            av.len()
        };

        // Assert that the file is currently valid.
        {
            let av = ManuallyDrop::new(AppendVec::new_from_file(&path, accounts_len));
            assert!(av.is_ok());
        }

        // Manually manipulate the `executable` byte of the first account.
        {
            const ACCOUNT_0_EXECUTABLE_OFFSET: u64 =
                (core::mem::size_of::<StoredMeta>() + offset_of!(AccountMeta, executable)) as u64;
            let crafted_executable = u8::MAX - 1;

            let mut file = OpenOptions::new().write(true).open(&path).unwrap();
            file.seek(SeekFrom::Start(ACCOUNT_0_EXECUTABLE_OFFSET))
                .unwrap();
            file.write_all(&[crafted_executable]).unwrap();
            file.flush().unwrap();
        }

        let result = AppendVec::new_from_file(&path, accounts_len);
        assert_matches!(result, Err(ref message) if message.to_string().contains("incorrect layout/length/data"));
    }

    #[test]
    fn test_type_layout() {
        assert_eq!(offset_of!(StoredMeta, write_version_obsolete), 0x00);
        assert_eq!(offset_of!(StoredMeta, data_len), 0x08);
        assert_eq!(offset_of!(StoredMeta, pubkey), 0x10);
        assert_eq!(mem::size_of::<StoredMeta>(), 0x30);

        assert_eq!(offset_of!(AccountMeta, lamports), 0x00);
        assert_eq!(offset_of!(AccountMeta, rent_epoch), 0x08);
        assert_eq!(offset_of!(AccountMeta, owner), 0x10);
        assert_eq!(offset_of!(AccountMeta, executable), 0x30);
        assert_eq!(mem::size_of::<AccountMeta>(), 0x38);
    }

    #[test]
    fn test_get_account_shared_data_if() {
        let temp_dir = TempDir::new().unwrap();
        let path = temp_dir.path().join("append_vec");
        let av = AppendVec::new(&path, 10_000);
        let account = AccountSharedData::new_with_data(123, vec![42; 165], &Pubkey::new_unique());
        let offset = av
            .append_account_test(&(Pubkey::new_unique(), account.clone()))
            .unwrap();

        for should_load in [false, true] {
            let loaded_account = av
                .get_account_shared_data_if(
                    offset,
                    |stored_lamports, stored_owner, stored_data_len| {
                        assert_eq!(stored_lamports, account.lamports());
                        assert_eq!(stored_owner, account.owner());
                        assert_eq!(stored_data_len, account.data().len());
                        should_load
                    },
                )
                .unwrap();
            assert_eq!(loaded_account.as_ref(), should_load.then_some(&account));
        }
    }

    #[test]
    fn test_get_account_shared_data_if_from_truncated_file() {
        let temp_dir = TempDir::new().unwrap();
        let path = temp_dir.path().join("append_vec");

        {
            // Set up a test account with data_len larger than PAGE_SIZE (i.e.
            // AppendVec internal buffer size is PAGESIZE).
            let data_len: usize = 2 * PAGE_SIZE;
            let pubkey = Pubkey::default();
            let account =
                AccountSharedData::new_with_data(100, vec![0; data_len], &Pubkey::default());
            // wrap AppendVec in ManuallyDrop to ensure we do not remove the backing file when dropped
            let av = ManuallyDrop::new(AppendVec::new(
                &path,
                AppendVec::calculate_stored_size(data_len),
            ));
            av.append_account_test(&(pubkey, account)).unwrap();
            av.flush().unwrap();
        }

        // Truncate the AppendVec to PAGESIZE. This will cause get_account* to fail to load the account.
        let truncated_accounts_len: usize = PAGE_SIZE;
        let file_info = FileInfo::new_from_path(&path).unwrap();
        let av =
            AppendVec::new_from_file_info_unchecked(file_info, truncated_accounts_len).unwrap();
        let account = av.get_account_shared_data_if(0, |_, _, _| true);
        assert!(account.is_none()); // Expect None to be returned.

        // the data runs past the end of the file, so the load fails whatever the load filter says
        assert_eq!(av.get_account_shared_data_if(0, |_, _, _| false), None);

        let result = av.get_stored_account_meta_callback(0, |_| true);
        assert!(result.is_none()); // Expect None to be returned.

        let result = av.get_stored_account_without_data_callback(0, |_| true);
        assert!(result.is_none()); // Expect None to be returned.
    }

    #[test]
    fn test_account_from_meta_entry_complete() {
        let temp_dir = TempDir::new().unwrap();
        let path = temp_dir.path().join("append_vec");
        let av = AppendVec::new(&path, 1024 * 1024);
        let (pubkey, account) = create_test_account(5);
        let index = av.append_account_test(&(pubkey, account.clone())).unwrap();
        let offset = file_offset_from_logical(index);
        let mut buffer = MetaEntryBuffer::new();
        let bytes = av.read_meta_entry_bytes(offset, &mut buffer).unwrap();
        let Some(AccountFromMetaEntry::Complete { account_meta, data }) =
            av.account_from_meta_entry(offset, bytes)
        else {
            panic!("expected the meta entry to hold the whole account");
        };
        let read = account_meta.into_account_shared_data(data.to_vec());
        assert!(accounts_equal(&read, &account));
    }

    #[test]
    fn test_account_from_meta_entry_partial() {
        let temp_dir = TempDir::new().unwrap();
        let path = temp_dir.path().join("append_vec");
        let av = AppendVec::new(&path, 1024 * 1024);
        let data_len = 2 * PAGE_SIZE;
        let account = AccountSharedData::new_with_data(
            100,
            (0..data_len).map(|i| i as u8).collect(),
            &Pubkey::default(),
        );
        let index = av
            .append_account_test(&(Pubkey::default(), account.clone()))
            .unwrap();
        let offset = file_offset_from_logical(index);
        let mut buffer = MetaEntryBuffer::new();
        let bytes = av.read_meta_entry_bytes(offset, &mut buffer).unwrap();
        let Some(AccountFromMetaEntry::Partial {
            address,
            account_meta,
            data_offset,
            data_len,
        }) = av.account_from_meta_entry(offset, bytes)
        else {
            panic!("expected the account's data to continue past the meta entry");
        };
        assert_eq!(address, Pubkey::default());
        let read = av
            .read_account_data(account_meta, data_offset, data_len)
            .unwrap();
        assert!(accounts_equal(&read, &account));
    }

    #[test]
    fn test_account_from_meta_entry_truncated_header() {
        let temp_dir = TempDir::new().unwrap();
        let path = temp_dir.path().join("append_vec");
        let av = AppendVec::new(&path, 1024 * 1024);
        let index = av.append_account_test(&create_test_account(5)).unwrap();
        // the meta entry ends inside the header
        av.current_len
            .store(STORE_META_OVERHEAD - 1, Ordering::Relaxed);
        let offset = file_offset_from_logical(index);
        let mut buffer = MetaEntryBuffer::new();
        let bytes = av.read_meta_entry_bytes(offset, &mut buffer).unwrap();
        assert_eq!(bytes.len(), STORE_META_OVERHEAD - 1);
        assert!(av.account_from_meta_entry(offset, bytes).is_none());
    }

    #[test]
    fn test_get_account_sizes() {
        const NUM_ACCOUNTS: usize = 37;
        let pubkeys: Vec<_> = std::iter::repeat_with(Pubkey::new_unique)
            .take(NUM_ACCOUNTS)
            .collect();

        let mut rng = rng();
        let mut accounts = Vec::with_capacity(pubkeys.len());
        let mut stored_sizes = Vec::with_capacity(pubkeys.len());
        for _ in &pubkeys {
            let lamports = rng.random();
            let data_len = rng.random_range(0..MAX_PERMITTED_DATA_LENGTH) as usize;
            let account =
                AccountSharedData::new_with_data(lamports, vec![0; data_len], &Pubkey::default());
            accounts.push(account);
            stored_sizes.push(AppendVec::calculate_stored_size(data_len));
        }
        let accounts = accounts;
        let stored_sizes = stored_sizes;
        let total_stored_size = stored_sizes.iter().sum();

        let temp_dir = TempDir::new().unwrap();
        let path = temp_dir.path().join("append_vec");
        let account_offsets = {
            let append_vec = AppendVec::new(&path, total_stored_size);
            // wrap AppendVec in ManuallyDrop to ensure we do not remove the backing file when dropped
            let append_vec = ManuallyDrop::new(append_vec);
            let slot = 77; // the specific slot does not matter
            let storable_accounts: Vec<_> = std::iter::zip(&pubkeys, &accounts).collect();
            let stored_accounts_info = append_vec
                .append_accounts(&(slot, storable_accounts.as_slice()))
                .unwrap();
            append_vec.flush().unwrap();
            stored_accounts_info.offsets
        };

        // re-open the append vec and get the account sizes to ensure they are correct
        let (append_vec, _) = AppendVec::new_from_file(&path, total_stored_size).unwrap();

        let account_sizes = append_vec
            .get_account_data_lens(account_offsets.iter().copied())
            .iter()
            .map(|len| AppendVec::calculate_stored_size(*len))
            .sum::<usize>();
        assert_eq!(account_sizes, total_stored_size);
    }

    /// A helper function for testing different scenario for scan_*.
    ///
    /// `modify_fn` is used to (optionally) modify the append vec before checks are performed.
    /// `check_fn` performs the check for the scan.
    fn test_scan_helper(
        modify_fn: impl Fn(&PathBuf, usize) -> usize,
        check_fn: impl Fn(&AppendVec, &[Pubkey], &[LogicalOffset], &[AccountSharedData]),
    ) {
        const NUM_ACCOUNTS: usize = 37;
        let pubkeys: Vec<_> = std::iter::repeat_with(solana_pubkey::new_rand)
            .take(NUM_ACCOUNTS)
            .collect();

        let mut rng = ChaChaRng::seed_from_u64(1337);
        let mut accounts = Vec::with_capacity(pubkeys.len());
        let mut total_stored_size = 0;
        for _ in &pubkeys {
            let lamports = rng.random();
            let data_len = rng.random_range(0..MAX_PERMITTED_DATA_LENGTH) as usize;
            let account =
                AccountSharedData::new_with_data(lamports, vec![0; data_len], &Pubkey::default());
            accounts.push(account);
            total_stored_size += AppendVec::calculate_stored_size(data_len);
        }
        let accounts = accounts;
        let total_stored_size = total_stored_size;

        let temp_dir = TempDir::new().unwrap();
        let path = temp_dir.path().join("append_vec");
        let account_offsets = {
            // wrap AppendVec in ManuallyDrop to ensure we do not remove the backing file when dropped
            let append_vec = ManuallyDrop::new(AppendVec::new(&path, total_stored_size));
            let slot = 42; // the specific slot does not matter
            let storable_accounts: Vec<_> = std::iter::zip(&pubkeys, &accounts).collect();
            let stored_accounts_info = append_vec
                .append_accounts(&(slot, storable_accounts.as_slice()))
                .unwrap();
            append_vec.flush().unwrap();
            stored_accounts_info.offsets
        };

        let total_stored_size = modify_fn(&path, total_stored_size);
        // now re-open the append vec and perform the scan and check it is correct
        let file_info = FileInfo::new_from_path(&path).unwrap();
        let append_vec = ManuallyDrop::new(
            AppendVec::new_from_file_info_unchecked(file_info, total_stored_size).unwrap(),
        );

        check_fn(&append_vec, &pubkeys, &account_offsets, &accounts);
    }

    /// A helper fn to test `scan_pubkeys`.
    fn test_scan_pubkeys_helper(modify_fn: impl Fn(&PathBuf, usize) -> usize) {
        test_scan_helper(
            modify_fn,
            |append_vec, pubkeys, _account_offsets, _accounts| {
                let mut i = 0;
                append_vec
                    .scan_pubkeys(|pubkey| {
                        assert_eq!(pubkey, pubkeys.get(i).unwrap());
                        i += 1;
                    })
                    .expect("must scan accounts storage");
                assert_eq!(i, pubkeys.len());
            },
        )
    }

    /// Test `scan_pubkey` for a valid account storage.
    #[test]
    fn test_scan_pubkeys() {
        test_scan_pubkeys_helper(|_, size| size);
    }

    /// Test `scan_pubkey` for storage with incomplete account meta data.
    #[test]
    fn test_scan_pubkeys_incomplete_data() {
        test_scan_pubkeys_helper(|path, size| {
            // Append 1 byte of data at the end of the storage file to simulate
            // incomplete account's meta data.
            let mut f = OpenOptions::new()
                .read(true)
                .append(true)
                .open(path)
                .unwrap();
            f.write_all(&[0xFF]).unwrap();
            size + 1
        });
    }

    /// Test `scan_pubkey` for storage which is missing the last account data
    #[test]
    fn test_scan_pubkeys_missing_account_data() {
        test_scan_pubkeys_helper(|path, size| {
            let fake_stored_meta = StoredMeta {
                write_version_obsolete: 0,
                data_len: 100,
                pubkey: solana_pubkey::new_rand(),
            };
            let fake_account_meta = AccountMeta {
                lamports: 100,
                rent_epoch: 10,
                owner: solana_pubkey::new_rand(),
                executable: false,
            };

            let stored_meta_slice: &[u8] = unsafe {
                std::slice::from_raw_parts(
                    (&fake_stored_meta as *const StoredMeta) as *const u8,
                    mem::size_of::<StoredMeta>(),
                )
            };
            let account_meta_slice: &[u8] = unsafe {
                std::slice::from_raw_parts(
                    (&fake_account_meta as *const AccountMeta) as *const u8,
                    mem::size_of::<AccountMeta>(),
                )
            };

            let mut f = OpenOptions::new()
                .read(true)
                .append(true)
                .open(path)
                .unwrap();

            f.write_all(stored_meta_slice).unwrap();
            f.write_all(account_meta_slice).unwrap();

            size + mem::size_of::<StoredMeta>() + mem::size_of::<AccountMeta>()
        });
    }

    /// A helper fn to test scan_stored_accounts_no_data
    fn test_scan_stored_accounts_no_data_helper(modify_fn: impl Fn(&PathBuf, usize) -> usize) {
        test_scan_helper(
            modify_fn,
            |append_vec, pubkeys, account_offsets, accounts| {
                let mut i = 0;
                append_vec
                    .scan_stored_accounts_no_data(|stored_account| {
                        let pubkey = pubkeys.get(i).unwrap();
                        let account = accounts.get(i).unwrap();
                        let offset = file_offset_from_logical(*account_offsets.get(i).unwrap());

                        assert_eq!(
                            stored_account.stored_size(),
                            AppendVec::calculate_stored_size(account.data().len()),
                        );
                        assert_eq!(stored_account.offset(), offset);
                        assert_eq!(stored_account.pubkey(), pubkey);
                        assert_eq!(stored_account.lamports(), account.lamports());
                        assert_eq!(stored_account.data_len(), account.data().len() as u64);

                        i += 1;
                        ControlFlow::Continue(())
                    })
                    .expect("must scan accounts storage");
                assert_eq!(i, accounts.len());
            },
        )
    }

    #[test]
    fn test_scan_stored_accounts_no_data() {
        test_scan_stored_accounts_no_data_helper(|_, size| size);
    }

    /// Test `scan_stored_accounts_no_data` for storage with incomplete account meta data.
    #[test]
    fn test_scan_stored_accounts_no_data_incomplete_data() {
        test_scan_stored_accounts_no_data_helper(|path, size| {
            // Append 1 byte of data at the end of the storage file to simulate
            // incomplete account's meta data.
            let mut f = OpenOptions::new()
                .read(true)
                .append(true)
                .open(path)
                .unwrap();
            f.write_all(&[0xFF]).unwrap();
            size + 1
        });
    }

    /// Test `scan_stored_accounts_no_data` for storage which is missing the last account data
    #[test]
    fn test_scan_stored_accounts_no_data_missing_account_data() {
        test_scan_stored_accounts_no_data_helper(|path, size| {
            let fake_stored_meta = StoredMeta {
                write_version_obsolete: 0,
                data_len: 100,
                pubkey: solana_pubkey::new_rand(),
            };
            let fake_account_meta = AccountMeta {
                lamports: 100,
                rent_epoch: 10,
                owner: solana_pubkey::new_rand(),
                executable: false,
            };

            let stored_meta_slice: &[u8] = unsafe {
                std::slice::from_raw_parts(
                    (&fake_stored_meta as *const StoredMeta) as *const u8,
                    mem::size_of::<StoredMeta>(),
                )
            };
            let account_meta_slice: &[u8] = unsafe {
                std::slice::from_raw_parts(
                    (&fake_account_meta as *const AccountMeta) as *const u8,
                    mem::size_of::<AccountMeta>(),
                )
            };

            let mut f = OpenOptions::new()
                .read(true)
                .append(true)
                .open(path)
                .unwrap();

            f.write_all(stored_meta_slice).unwrap();
            f.write_all(account_meta_slice).unwrap();

            size + mem::size_of::<StoredMeta>() + mem::size_of::<AccountMeta>()
        });
    }

    /// A helper fn to test scan_accounts_stored_meta
    ///
    /// `modify_fn` is used to (optionally) modify the append vec before checks are performed.
    fn test_scan_accounts_stored_meta_helper(modify_fn: impl Fn(&PathBuf, usize) -> usize) {
        test_scan_helper(
            modify_fn,
            |append_vec, pubkeys, account_offsets, accounts| {
                let mut i = 0;
                append_vec
                    .scan_accounts_stored_meta(|stored_account| {
                        let pubkey = pubkeys.get(i).unwrap();
                        let offset = file_offset_from_logical(*account_offsets.get(i).unwrap());
                        let account = accounts.get(i).unwrap();

                        assert_eq!(stored_account.pubkey(), pubkey);
                        assert_eq!(stored_account.offset(), offset);
                        assert!(accounts_equal(&stored_account, account));

                        i += 1;
                        ControlFlow::Continue(())
                    })
                    .expect("must scan accounts storage");
                assert_eq!(i, accounts.len());
            },
        )
    }

    /// Test `scan_accounts_stored_meta` for a normal/good storage.
    #[test]
    fn test_scan_accounts_stored_meta() {
        test_scan_accounts_stored_meta_helper(|_, size| size);
    }

    /// Test `scan_accounts_stored_meta` for a storage with incomplete account meta data.
    #[test]
    fn test_scan_accounts_stored_meta_incomplete_meta_data() {
        test_scan_accounts_stored_meta_helper(|path, size| {
            // Append 1 byte of data at the end of the storage file to simulate
            // incomplete account's meta data.
            let mut f = OpenOptions::new()
                .read(true)
                .append(true)
                .open(path)
                .unwrap();
            f.write_all(&[0xFF]).unwrap();
            size + 1
        });
    }

    /// Test `scan_accounts_stored_meta` for a storage that is missing the last account data.
    #[test]
    fn test_scan_accounts_stored_meta_missing_account_data() {
        test_scan_accounts_stored_meta_helper(|path, size| {
            let fake_stored_meta = StoredMeta {
                write_version_obsolete: 0,
                data_len: 100,
                pubkey: solana_pubkey::new_rand(),
            };
            let fake_account_meta = AccountMeta {
                lamports: 100,
                rent_epoch: 10,
                owner: solana_pubkey::new_rand(),
                executable: false,
            };

            let stored_meta_slice: &[u8] = unsafe {
                std::slice::from_raw_parts(
                    (&fake_stored_meta as *const StoredMeta) as *const u8,
                    mem::size_of::<StoredMeta>(),
                )
            };
            let account_meta_slice: &[u8] = unsafe {
                std::slice::from_raw_parts(
                    (&fake_account_meta as *const AccountMeta) as *const u8,
                    mem::size_of::<AccountMeta>(),
                )
            };

            let mut f = OpenOptions::new()
                .read(true)
                .append(true)
                .open(path)
                .unwrap();

            f.write_all(stored_meta_slice).unwrap();
            f.write_all(account_meta_slice).unwrap();

            size + mem::size_of::<StoredMeta>() + mem::size_of::<AccountMeta>()
        });
    }

    // Test to make sure that `is_dirty` is tracked properly
    // * `reopen_as_readonly()` moves `is_dirty`
    // * `flush()` clears `is_dirty`
    #[test_case(false)]
    #[test_case(true)]
    fn test_is_dirty(begins_dirty: bool) {
        let temp_dir = TempDir::new().unwrap();
        let path = temp_dir.path().join("append_vec");

        let mut av1 = AppendVec::new(&path, 1024 * 1024);
        // don't delete the file when the AppendVec is dropped (let TempDir do it)
        *av1.remove_file_on_drop.get_mut() = false;

        // ensure the append vec begins not dirty
        assert!(!*av1.is_dirty.get_mut());

        if begins_dirty {
            av1.append_account_test(&create_test_account(10)).unwrap();
        }
        assert_eq!(*av1.is_dirty.get_mut(), begins_dirty);

        let mut av2 = av1.reopen_as_readonly_file_io().unwrap().unwrap();
        // don't delete the file when the AppendVec is dropped (let TempDir do it)
        *av2.remove_file_on_drop.get_mut() = false;

        // ensure `is_dirty` is moved
        assert!(!*av1.is_dirty.get_mut());
        assert_eq!(*av2.is_dirty.get_mut(), begins_dirty);

        // ensure we can flush the new append vec
        assert!(av2.flush().is_ok());
        // and now should not be dirty
        assert!(!*av2.is_dirty.get_mut());

        // ensure we can flush the old append vec too
        assert!(av1.flush().is_ok());
        // and now should not be dirty
        assert!(!*av1.is_dirty.get_mut());
    }

    /// Test converting between FileOffset and LogicalOffset.
    #[test]
    fn test_logical_file_offset_conversion() {
        assert_eq!(file_offset_from_logical(0), 0);
        assert_eq!(file_offset_from_logical(1), 8);
        assert_eq!(logical_offset_from_file(0), Some(0));
        assert_eq!(logical_offset_from_file(8), Some(1));
        assert_eq!(logical_offset_from_file(1), None);
        assert_eq!(
            logical_offset_from_file(MAXIMUM_APPEND_VEC_FILE_SIZE - 8),
            Some(MAX_LOGICAL_OFFSET),
        );
        assert_eq!(logical_offset_from_file(MAXIMUM_APPEND_VEC_FILE_SIZE), None);
    }

    /// Ensure the scan_accounts() fns respect their callback's control flow.
    #[test]
    fn test_scan_accounts_control_flow() {
        let temp_dir = TempDir::new().unwrap();
        let path = temp_dir.path().join("append_vec");
        let av = AppendVec::new(&path, 10_000);

        let num_accounts = 9;
        let accounts: Box<_> = iter::repeat_with(|| {
            (
                Pubkey::new_unique(),
                AccountSharedData::empty(1, &Pubkey::default()),
            )
        })
        .take(num_accounts)
        .collect();

        let slot = 11; // value does not matter
        av.append_accounts(&(slot, &*accounts)).unwrap();

        let stop_at = num_accounts - 4;
        let mut i = 0;
        av.scan_accounts_stored_meta(|_stored_account| {
            i += 1;
            if i == stop_at {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        })
        .unwrap();
        // ensure the scan visited the expected number of accounts
        assert_eq!(i, stop_at);

        let stop_at = num_accounts - 2;
        let mut i = 0;
        av.scan_stored_accounts_no_data(|_stored_account| {
            i += 1;
            if i == stop_at {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        })
        .unwrap();
        // ensure the scan visited the expected number of accounts
        assert_eq!(i, stop_at);
    }
}
