use {
    crate::FileSize,
    agave_io_uring::{Completion, Ring, RingAccess as _, RingOp, io_uring_supported},
    io_uring::{IoUring, opcode, squeue, types},
    log::warn,
    std::{
        collections::VecDeque, fs::File, io, mem::MaybeUninit, os::fd::AsRawFd as _, time::Duration,
    },
};

/// Maximum number of iowq workers, which run the reads that set `use_iowq_thread`
const MAX_IOWQ_WORKERS: u32 = 4;

/// A read of a file at an offset into one or two buffers.
///
/// The reader holds the read from `push` until it completes, so the read keeps its file open and
/// its buffers in place for the kernel.
///
/// A read must own its buffers. If a reader with reads in flight is leaked, its reads leak with it
/// and the kernel keeps writing to their buffers. A borrowed buffer could be freed by then.
pub trait RingFileRead: 'static {
    /// The file to read
    fn file(&self) -> &File;

    /// The offset in `file()` to read at
    fn offset(&self) -> FileSize;

    /// The buffers to fill, in order. An empty second buffer reads into the first alone.
    ///
    /// The buffers may be uninitialized. The kernel only writes to them, and the caller must only
    /// read the bytes a completed read reports.
    fn buffers(&mut self) -> [&mut [u8]; 2];

    /// Whether the read runs on an iowq thread. Otherwise bytes in the page cache are copied
    /// during the submit, which stalls the submitting thread for a large read.
    fn use_iowq_thread(&self) -> bool;
}

/// Completed reads with the number of bytes each read
type CompletedReads<R> = VecDeque<(R, io::Result<usize>)>;

/// Each read is pushed, completes in any order and is then taken with `pop_completed`.
pub struct RingFileReader<R: RingFileRead> {
    ring: Ring<CompletedReads<R>, ReadOp<R>>,
}

impl<R: RingFileRead> RingFileReader<R> {
    /// Creates a reader with at most `max_in_flight` reads in flight
    pub fn new(max_in_flight: u32) -> io::Result<Self> {
        if !io_uring_supported() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "io_uring is unsupported",
            ));
        }
        let ring = IoUring::builder()
            // `Ring` holds at most one op per completion queue entry, so this caps reads in flight
            // at `max_in_flight`. By default the kernel makes the completion queue twice as big so
            // cap it here.
            .setup_cqsize(max_in_flight)
            .build(max_in_flight)?;
        if let Err(err) = ring
            .submitter()
            .register_iowq_max_workers(&mut [MAX_IOWQ_WORKERS, 1])
        {
            warn!("ring file reader iowq workers are not capped: {err}");
        }
        Ok(Self {
            ring: Ring::new(ring, VecDeque::with_capacity(max_in_flight as usize)),
        })
    }

    /// Queues `read`. It is not sent to the kernel until `submit`. When the maximum number of
    /// reads are in flight this first waits for one to complete.
    pub fn push(&mut self, read: R) -> io::Result<()> {
        self.ring.push(ReadOp {
            read: Some(read),
            iovecs: [MaybeUninit::uninit(); 2],
        })
    }

    /// Submits queued reads. Reads that complete during the submit are ready for `pop_completed`.
    pub fn submit(&mut self) -> io::Result<()> {
        self.ring.submit()?;
        self.ring.process_completions()
    }

    /// Submits queued reads and waits up to `timeout` for a read to complete
    pub fn submit_and_wait(&mut self, timeout: Duration) -> io::Result<()> {
        self.ring.submit_and_wait(1, Some(timeout))?;
        self.ring.process_completions()
    }

    /// Takes the oldest completed read and the number of bytes it read
    pub fn pop_completed(&mut self) -> Option<(R, io::Result<usize>)> {
        self.ring.context_mut().pop_front()
    }

    /// Waits for every read in flight to complete
    pub fn drain(&mut self) -> io::Result<()> {
        self.ring.drain()
    }
}

impl<R: RingFileRead> Drop for RingFileReader<R> {
    fn drop(&mut self) {
        // the kernel writes into the reads' buffers, so let them finish before freeing them
        if let Err(err) = self.drain() {
            warn!("ring file reader failed to drain: {err}");
        }
    }
}

struct ReadOp<R> {
    /// Taken when the read completes
    read: Option<R>,
    /// Set by `entry` for a read into two buffers. Kept here because the kernel reads them after
    /// `entry` returns.
    iovecs: [MaybeUninit<libc::iovec>; 2],
}

impl<R: RingFileRead> RingOp<CompletedReads<R>> for ReadOp<R> {
    fn entry(&mut self) -> squeue::Entry {
        let read = self
            .read
            .as_mut()
            .expect("a read is held until it completes");
        let fd = types::Fd(read.file().as_raw_fd());
        let offset = read.offset();
        let use_iowq_thread = read.use_iowq_thread();
        // SAFETY: the kernel writes to the buffers after this borrow ends. They stay valid because
        // the ring keeps this op, and so `read`, in place and untouched until the read completes.
        let [first, second] = read.buffers();
        let entry = if second.is_empty() {
            opcode::Read::new(fd, first.as_mut_ptr(), first.len() as u32)
                .offset(offset)
                .build()
        } else {
            for (iovec, buffer) in self.iovecs.iter_mut().zip([first, second]) {
                iovec.write(libc::iovec {
                    iov_base: buffer.as_mut_ptr().cast(),
                    iov_len: buffer.len(),
                });
            }
            // SAFETY: both iovecs are written above. The kernel reads them during the submit and
            // they stay in place until then because the ring does not move this op once it calls
            // `entry`.
            opcode::Readv::new(fd, self.iovecs.as_ptr().cast(), self.iovecs.len() as u32)
                .offset(offset)
                .build()
        };
        if use_iowq_thread {
            entry.flags(squeue::Flags::ASYNC)
        } else {
            entry
        }
    }

    fn complete(
        &mut self,
        completion: &mut Completion<CompletedReads<R>, Self>,
        res: io::Result<i32>,
    ) -> io::Result<()> {
        let read = self.read.take().expect("a read is held until it completes");
        let bytes_read = res.map(|bytes_read| bytes_read as usize);
        completion.context_mut().push_back((read, bytes_read));
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::arithmetic_side_effects)]
mod tests {
    use {
        super::*,
        std::{io::Write as _, mem, sync::mpsc},
    };

    const FILE_LEN: usize = 16 * 1024;

    struct TestRead {
        file: File,
        offset: FileSize,
        first: Vec<u8>,
        second: Vec<u8>,
        use_iowq_thread: bool,
        /// Receives `first` when the reader frees the read
        dropped: Option<mpsc::Sender<Vec<u8>>>,
    }

    impl RingFileRead for TestRead {
        fn file(&self) -> &File {
            &self.file
        }

        fn offset(&self) -> FileSize {
            self.offset
        }

        fn buffers(&mut self) -> [&mut [u8]; 2] {
            [&mut self.first, &mut self.second]
        }

        fn use_iowq_thread(&self) -> bool {
            self.use_iowq_thread
        }
    }

    impl Drop for TestRead {
        fn drop(&mut self) {
            if let Some(dropped) = &self.dropped {
                _ = dropped.send(mem::take(&mut self.first));
            }
        }
    }

    /// The `len` bytes a test file holds at `offset`
    fn expected_bytes(offset: usize, len: usize) -> Vec<u8> {
        (offset..offset + len).map(|offset| offset as u8).collect()
    }

    fn new_test_file() -> File {
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(&expected_bytes(0, FILE_LEN)).unwrap();
        file
    }

    /// Waits for a read to complete
    fn wait_for_completed(reader: &mut RingFileReader<TestRead>) -> (TestRead, io::Result<usize>) {
        loop {
            if let Some(completed) = reader.pop_completed() {
                return completed;
            }
            reader.submit_and_wait(Duration::from_millis(10)).unwrap();
        }
    }

    #[test]
    fn test_read_one_buffer() {
        let file = new_test_file();
        let mut reader = RingFileReader::new(4).unwrap();
        reader
            .push(TestRead {
                file,
                offset: 100,
                first: vec![0; 300],
                second: Vec::new(),
                use_iowq_thread: false,
                dropped: None,
            })
            .unwrap();

        let (read, result) = wait_for_completed(&mut reader);
        assert_eq!(result.unwrap(), 300);
        assert_eq!(read.first, expected_bytes(100, 300));
        assert!(reader.pop_completed().is_none());
    }

    #[test]
    fn test_read_two_buffers_on_iowq_thread() {
        let file = new_test_file();
        let mut reader = RingFileReader::new(4).unwrap();
        reader
            .push(TestRead {
                file,
                offset: 5000,
                first: vec![0; 6000],
                second: vec![0; 36],
                use_iowq_thread: true,
                dropped: None,
            })
            .unwrap();

        let (read, result) = wait_for_completed(&mut reader);
        assert_eq!(result.unwrap(), 6036);
        assert_eq!(read.first, expected_bytes(5000, 6000));
        assert_eq!(read.second, expected_bytes(11000, 36));
    }

    #[test]
    fn test_read_past_end_of_file() {
        let file = new_test_file();
        let mut reader = RingFileReader::new(4).unwrap();
        // only the first 100 bytes are in the file
        reader
            .push(TestRead {
                file: file.try_clone().unwrap(),
                offset: (FILE_LEN - 100) as FileSize,
                first: vec![0; 300],
                second: Vec::new(),
                use_iowq_thread: false,
                dropped: None,
            })
            .unwrap();
        let (read, result) = wait_for_completed(&mut reader);
        assert_eq!(result.unwrap(), 100);
        assert_eq!(read.first[..100], expected_bytes(FILE_LEN - 100, 100));

        reader
            .push(TestRead {
                file,
                offset: FILE_LEN as FileSize,
                first: vec![0; 300],
                second: Vec::new(),
                use_iowq_thread: false,
                dropped: None,
            })
            .unwrap();
        let (_, result) = wait_for_completed(&mut reader);
        assert_eq!(result.unwrap(), 0);
    }

    #[test]
    fn test_more_reads_than_max_in_flight() {
        const MAX_IN_FLIGHT: u32 = 2;
        const NUM_READS: usize = 16;
        const READ_LEN: usize = 64;
        let file = new_test_file();
        let mut reader = RingFileReader::new(MAX_IN_FLIGHT).unwrap();
        // pushing waits for a completion once `MAX_IN_FLIGHT` reads are in flight
        for index in 0..NUM_READS {
            reader
                .push(TestRead {
                    file: file.try_clone().unwrap(),
                    offset: (index * READ_LEN) as FileSize,
                    first: vec![0; READ_LEN],
                    second: Vec::new(),
                    use_iowq_thread: index % 2 == 0,
                    dropped: None,
                })
                .unwrap();
        }

        for _ in 0..NUM_READS {
            let (read, result) = wait_for_completed(&mut reader);
            assert_eq!(result.unwrap(), READ_LEN);
            assert_eq!(read.first, expected_bytes(read.offset as usize, READ_LEN));
        }
        assert!(reader.pop_completed().is_none());
    }

    #[test]
    fn test_drop_waits_for_reads_in_flight() {
        let file = new_test_file();
        let (sender, receiver) = mpsc::channel();
        let mut reader = RingFileReader::new(4).unwrap();
        // not submitted, so only the drop sends it to the kernel
        reader
            .push(TestRead {
                file,
                offset: 0,
                first: vec![0; FILE_LEN],
                second: Vec::new(),
                use_iowq_thread: true,
                dropped: Some(sender),
            })
            .unwrap();

        drop(reader);
        // the read's buffer is freed only after the read completes
        assert_eq!(receiver.recv().unwrap(), expected_bytes(0, FILE_LEN));
    }
}
