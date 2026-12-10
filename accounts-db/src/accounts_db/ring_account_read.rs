//! A read of an account on a `RingFileReader`. It reads the account's meta entry, which holds
//! nearly every account in full, and then its data entry if it does not.

// Only Linux has io_uring to read on
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use {
    crate::{
        account_storage::{
            LoadedAccountAccessor,
            meta_entry_read::{AccountFromMetaEntry, AccountMetaOwned, META_ENTRY_BUFFER_SIZE},
        },
        accounts_file::AccountsFileError,
    },
    solana_account::AccountSharedData,
    solana_clock::Slot,
    solana_pubkey::Pubkey,
    std::{io, slice, time::Instant},
};
#[cfg(target_os = "linux")]
use {
    agave_fs::{FileSize, RingFileRead},
    std::fs::File,
};

/// The account a read is for
pub struct AccountRead {
    pub pubkey: Pubkey,
    pub slot: Slot,
    /// where the account is stored, which keeps its file open until the read completes
    pub accessor: LoadedAccountAccessor,
}

/// A read of an account's meta entry or data entry
pub struct ReadOp {
    account: AccountRead,
    buffer: Vec<u8>,
    pushed: Instant,
    read: Read,
}

impl ReadOp {
    /// A read of the account's meta entry into `buffer`. Errors if its offset is at or past the end
    /// of the accounts.
    pub fn try_new_meta_entry_read(
        account: AccountRead,
        buffer: Vec<u8>,
    ) -> Result<Self, AccountsFileError> {
        let (_, file_len) = account.accessor.accounts_file().meta_entry_file();
        let file_offset = account.accessor.meta_entry_file_offset();
        // The entry's size is unknown until it is parsed, so read a whole buffer. Stop at the end
        // of the accounts since the file can extend past them.
        let read_len = file_len
            .saturating_sub(file_offset)
            .min(META_ENTRY_BUFFER_SIZE as u64) as usize;
        if read_len == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "meta entry offset is at or past the end of the accounts",
            )
            .into());
        }
        Ok(Self {
            account,
            buffer,
            pushed: Instant::now(),
            read: Read::MetaEntry(MetaEntryOp {
                file_offset,
                read_len,
            }),
        })
    }

    fn new_data_read(
        account: AccountRead,
        account_meta: AccountMetaOwned,
        data_offset: u64,
        data_len: usize,
    ) -> Self {
        let buffer = Vec::with_capacity(data_len);
        Self {
            account,
            buffer,
            pushed: Instant::now(),
            read: Read::Data(DataOp {
                account_meta,
                data_offset,
                data_len,
            }),
        }
    }

    /// The read of the fixed portion of a split file's data entry, after its `data`
    fn new_data_entry_fixed_read(
        account: AccountRead,
        account_meta: AccountMetaOwned,
        data: Vec<u8>,
        data_offset: u64,
    ) -> Self {
        let buffer = Vec::with_capacity(account.accessor.accounts_file().data_entry_fixed_size());
        Self {
            account,
            buffer,
            pushed: Instant::now(),
            read: Read::DataEntryFixed(DataEntryFixedOp {
                account_meta,
                data_offset,
                data_len: data.len(),
                data,
            }),
        }
    }

    /// Whether this reads the account's data after its meta entry
    pub fn is_data_read(&self) -> bool {
        matches!(self.read, Read::Data(_))
    }

    /// When the read was pushed
    pub fn pushed(&self) -> Instant {
        self.pushed
    }

    /// Handles the completed read. Returns the account or its next read, and a meta entry read's
    /// buffer, whose contents are parsed or copied.
    pub fn complete(self, result: io::Result<usize>) -> (Completed, Option<Vec<u8>>) {
        let Self {
            account,
            mut buffer,
            pushed: _,
            read,
        } = self;
        let bytes_read = match result {
            Ok(bytes_read) => bytes_read,
            Err(err) => {
                // a meta entry read's buffer is still reused
                let buffer = matches!(read, Read::MetaEntry(_)).then_some(buffer);
                return (Completed::Account(account, Err(err.into())), buffer);
            }
        };
        // SAFETY: the read wrote the first `bytes_read` bytes, which are within the slice `buffer()`
        // gave it, and so within the capacity
        unsafe { buffer.set_len(bytes_read) };
        match read {
            Read::MetaEntry(op) => op.complete(account, buffer),
            Read::Data(op) => (op.complete(account, buffer), None),
            Read::DataEntryFixed(op) => (op.complete(account, buffer), None),
        }
    }
}

/// What a completed read leaves
pub enum Completed {
    /// the account, or why it could not be read
    Account(AccountRead, Result<AccountSharedData, AccountsFileError>),
    /// another read the account needs
    NextRead(ReadOp),
}

#[cfg(target_os = "linux")]
impl RingFileRead for ReadOp {
    fn file(&self) -> &File {
        let accounts = self.account.accessor.accounts_file();
        match &self.read {
            Read::MetaEntry(_) => accounts.meta_entry_file().0,
            Read::Data(_) | Read::DataEntryFixed(_) => {
                accounts
                    .account_data_file()
                    .expect("a data entry read is of the data file")
                    .0
            }
        }
    }

    fn offset(&self) -> FileSize {
        match &self.read {
            Read::MetaEntry(op) => op.file_offset,
            Read::Data(op) => op.data_offset,
            Read::DataEntryFixed(op) => op.data_offset + op.data_len as u64,
        }
    }

    fn buffer(&mut self) -> &mut [u8] {
        let len = match &self.read {
            Read::MetaEntry(op) => op.read_len,
            Read::Data(op) => op.data_len,
            Read::DataEntryFixed(_) => self.buffer.capacity(),
        };
        debug_assert!(len <= self.buffer.capacity());
        // SAFETY: each op allocates `buffer` with at least `len` bytes of capacity. The bytes may be
        // uninitialized: the read only writes them, and completion sets the length to only those
        // it wrote.
        unsafe { slice::from_raw_parts_mut(self.buffer.as_mut_ptr(), len) }
    }

    fn use_iowq_thread(&self) -> bool {
        // copying a large account during submit would stall this thread
        matches!(self.read, Read::Data(_))
    }
}

enum Read {
    MetaEntry(MetaEntryOp),
    Data(DataOp),
    DataEntryFixed(DataEntryFixedOp),
}

/// Reads an account's meta entry into its buffer
struct MetaEntryOp {
    /// the entry's offset in `meta_entry_file()`
    file_offset: u64,
    read_len: usize,
}

impl MetaEntryOp {
    /// Finishes the account or returns the read of its data entry, and gives back the buffer
    fn complete(self, account: AccountRead, buffer: Vec<u8>) -> (Completed, Option<Vec<u8>>) {
        let Self {
            file_offset,
            read_len: _,
        } = self;
        let accounts = account.accessor.accounts_file();
        let from_meta_entry = accounts.account_from_meta_entry(file_offset, &buffer);
        let completed = match from_meta_entry {
            Ok(AccountFromMetaEntry::Complete { account_meta, data }) => Completed::Account(
                account,
                Ok(account_meta.into_account_shared_data(data.to_vec())),
            ),
            Ok(AccountFromMetaEntry::Partial {
                address: _,
                account_meta,
                data_offset,
                data_len,
            }) => Completed::NextRead(ReadOp::new_data_read(
                account,
                account_meta,
                data_offset,
                data_len,
            )),
            // the meta entry did not parse or its data entry runs past the end of the file
            Err(err) => Completed::Account(account, Err(err)),
        };
        (completed, Some(buffer))
    }
}

/// Reads an account's data into its own buffer
struct DataOp {
    account_meta: AccountMetaOwned,
    data_offset: u64,
    data_len: usize,
}

impl DataOp {
    /// The account, or why the read is incomplete or not its
    fn complete(self, account: AccountRead, data: Vec<u8>) -> Completed {
        let Self {
            account_meta,
            data_offset,
            data_len,
        } = self;

        if data.len() != data_len {
            return Completed::Account(
                account,
                Err(io::Error::from(io::ErrorKind::UnexpectedEof).into()),
            );
        }

        if account.accessor.accounts_file().data_entry_fixed_size() == 0 {
            Completed::Account(account, Ok(account_meta.into_account_shared_data(data)))
        } else {
            Completed::NextRead(ReadOp::new_data_entry_fixed_read(
                account,
                account_meta,
                data,
                data_offset,
            ))
        }
    }
}

/// Reads the fixed portion of a split file's data entry, which follows the account's data
struct DataEntryFixedOp {
    account_meta: AccountMetaOwned,
    data_offset: u64,
    data_len: usize,
    data: Vec<u8>,
}

impl DataEntryFixedOp {
    /// The account, or why the read is incomplete or not its
    fn complete(self, account: AccountRead, data_entry_fixed: Vec<u8>) -> Completed {
        let Self {
            account_meta,
            data_offset: _,
            data_len,
            data,
        } = self;
        let accounts = account.accessor.accounts_file();
        let checked =
            accounts.validate_data_entry_fixed(&account.pubkey, data_len, &data_entry_fixed);
        match checked {
            Ok(()) => Completed::Account(account, Ok(account_meta.into_account_shared_data(data))),
            // Either the read didn't complete, or we found the wrong account
            Err(err) => Completed::Account(account, Err(err)),
        }
    }
}
