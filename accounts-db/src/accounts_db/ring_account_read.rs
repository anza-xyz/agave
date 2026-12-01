//! A read of an account on a `RingFileReader`. It reads the account's meta entry, which holds
//! nearly every account in full, and then its data entry if it does not.

// Only Linux has io_uring to read on
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use {
    crate::{
        account_storage::{
            LoadedAccountAccessor,
            meta_entry_read::{
                AccountFromMetaEntry, AccountMetaOwned, META_ENTRY_BUFFER_SIZE, MetaEntryBuffer,
            },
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
    pushed: Instant,
    read: Read,
}

impl ReadOp {
    /// A read of the account's meta entry into `buffer`. Errors if its offset is at or past the end
    /// of the accounts.
    pub fn try_new_meta_entry_read(
        account: AccountRead,
        buffer: Box<MetaEntryBuffer>,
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
            pushed: Instant::now(),
            read: Read::MetaEntry(MetaEntryOp {
                file_offset,
                read_len,
                buffer,
            }),
        })
    }

    fn new_data_read(
        account: AccountRead,
        account_meta: AccountMetaOwned,
        data_offset: u64,
        data_len: usize,
    ) -> Self {
        let data_entry_fixed_size = account.accessor.accounts_file().data_entry_fixed_size();
        Self {
            account,
            pushed: Instant::now(),
            read: Read::Data(DataOp {
                account_meta,
                data_offset,
                data_len,
                data: Vec::with_capacity(data_len),
                data_entry_fixed: vec![0; data_entry_fixed_size],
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

    /// Handles the completed read. Returns the account or the read of its data entry, and a meta
    /// entry read's buffer, whose contents are parsed or copied.
    pub fn complete(self, result: io::Result<usize>) -> (Completed, Option<Box<MetaEntryBuffer>>) {
        let Self {
            account,
            pushed: _,
            read,
        } = self;
        match read {
            Read::MetaEntry(op) => {
                let (completed, buffer) = op.complete(account, result);
                (completed, Some(buffer))
            }
            Read::Data(op) => {
                let account_data = op.complete(&account, result);
                (Completed::Account(account, account_data), None)
            }
        }
    }
}

/// What a completed read leaves
pub enum Completed {
    /// the account, or why it could not be read
    Account(AccountRead, Result<AccountSharedData, AccountsFileError>),
    /// the account's data entry still needs reading
    DataRead(ReadOp),
}

#[cfg(target_os = "linux")]
impl RingFileRead for ReadOp {
    fn file(&self) -> &File {
        let accounts = self.account.accessor.accounts_file();
        match &self.read {
            Read::MetaEntry(_) => accounts.meta_entry_file().0,
            Read::Data(_) => {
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
        }
    }

    fn buffers(&mut self) -> [&mut [u8]; 2] {
        match &mut self.read {
            Read::MetaEntry(op) => op.buffers(),
            Read::Data(op) => op.buffers(),
        }
    }

    fn use_iowq_thread(&self) -> bool {
        // copying a large account during submit would stall this thread
        matches!(self.read, Read::Data(_))
    }
}

enum Read {
    MetaEntry(MetaEntryOp),
    Data(DataOp),
}

/// Reads an account's meta entry into its buffer
struct MetaEntryOp {
    /// the entry's offset in `meta_entry_file()`
    file_offset: u64,
    read_len: usize,
    buffer: Box<MetaEntryBuffer>,
}

impl MetaEntryOp {
    fn buffers(&mut self) -> [&mut [u8]; 2] {
        // SAFETY: the read only writes the bytes, and completion reads only those it wrote
        let bytes = unsafe { self.buffer.bytes_mut(self.read_len) };
        [bytes, &mut []]
    }

    /// Finishes the account or returns the read of its data entry, and gives back the buffer
    fn complete(
        self,
        account: AccountRead,
        result: io::Result<usize>,
    ) -> (Completed, Box<MetaEntryBuffer>) {
        let Self {
            file_offset,
            read_len: _,
            mut buffer,
        } = self;
        let accounts = account.accessor.accounts_file();
        let from_meta_entry = result
            .map_err(AccountsFileError::from)
            .and_then(|bytes_read| {
                // SAFETY: the read initialized the first `bytes_read` bytes
                let bytes = unsafe { buffer.bytes_mut(bytes_read) };
                accounts.account_from_meta_entry(file_offset, bytes)
            });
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
            }) => Completed::DataRead(ReadOp::new_data_read(
                account,
                account_meta,
                data_offset,
                data_len,
            )),
            // the read failed, the meta entry did not parse or its data entry runs past the end of
            // the file
            Err(err) => Completed::Account(account, Err(err)),
        };
        (completed, buffer)
    }
}

/// Reads an account's data into its own buffer, followed by the fixed portion of a split file's
/// data entry
struct DataOp {
    account_meta: AccountMetaOwned,
    data_offset: u64,
    data_len: usize,
    data: Vec<u8>,
    /// the fixed portion of a split file's data entry. Empty for an append vec.
    data_entry_fixed: Vec<u8>,
}

impl DataOp {
    /// `data`'s spare capacity, then `data_entry_fixed`
    fn buffers(&mut self) -> [&mut [u8]; 2] {
        // SAFETY: `data` has `data_len` bytes of spare capacity. The read only writes them, and
        // completion reads only those it wrote.
        let data = unsafe { slice::from_raw_parts_mut(self.data.as_mut_ptr(), self.data_len) };
        [data, &mut self.data_entry_fixed]
    }

    /// The account, or why the read is incomplete or not its
    fn complete(
        self,
        account: &AccountRead,
        result: io::Result<usize>,
    ) -> Result<AccountSharedData, AccountsFileError> {
        let Self {
            account_meta,
            data_offset: _,
            data_len,
            mut data,
            data_entry_fixed,
        } = self;
        let accounts = account.accessor.accounts_file();
        result
            .map_err(AccountsFileError::from)
            .and_then(|bytes_read| {
                accounts.validate_data_entry_read(
                    &account.pubkey,
                    data_len,
                    bytes_read,
                    &data_entry_fixed,
                )
            })
            .map(|()| {
                // SAFETY: the check above confirmed the read filled all `data_len` bytes of spare
                // capacity
                unsafe { data.set_len(data_len) };
                account_meta.into_account_shared_data(data)
            })
    }
}
