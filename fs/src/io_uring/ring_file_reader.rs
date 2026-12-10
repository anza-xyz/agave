use {
    crate::FileSize,
    agave_io_uring::{Completion, Ring, RingAccess as _, RingOp, io_uring_supported},
    io_uring::{IoUring, opcode, squeue, types},
    log::warn,
    std::{collections::VecDeque, io, os::fd::RawFd, time::Duration},
};

/// Maximum number of iowq workers, which run the reads that set `use_iowq_thread`
const MAX_IOWQ_WORKERS: u32 = 4;

pub struct Read {
    pub fd: RawFd,
    pub offset: FileSize,
    pub len: usize,
    pub buf: Vec<u8>,
    pub use_iowq_thread: bool,
}

pub struct Completed {
    pub buf: Vec<u8>,
    pub res: io::Result<()>,
}
/// A read of a file at an offset
///
/// The reader holds the read from `push` until it completes, so the read keeps its file open. It
/// also holds the buffer `target` gives it until then, and hands it back with the completed read.
///
/// If a reader with reads in flight is leaked, their buffers leak with it, so the kernel never
/// writes to freed memory.
pub trait RingFileRead: 'static {
    /// Information on the read entry. This is temporary for this commit
    fn target(&mut self) -> Read;
}

/// Completed reads with their buffer
type CompletedReads<R> = VecDeque<(R, Completed)>;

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
            target: None,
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

    /// Takes the oldest completed read, its buffer
    pub fn pop_completed(&mut self) -> Option<(R, Completed)> {
        self.ring.context_mut().pop_front()
    }

    /// Waits for every read in flight to complete
    pub fn drain(&mut self) -> io::Result<()> {
        self.ring.drain()
    }
}

impl<R: RingFileRead> Drop for RingFileReader<R> {
    fn drop(&mut self) {
        // the kernel writes into the reads' buffer, so let them finish before freeing them
        if let Err(err) = self.drain() {
            warn!("ring file reader failed to drain: {err}");
        }
    }
}

struct ReadOp<R> {
    /// Taken when the read completes
    read: Option<R>,
    target: Option<Read>,
}

impl<R: RingFileRead> RingOp<CompletedReads<R>> for ReadOp<R> {
    fn entry(&mut self) -> squeue::Entry {
        let read = self
            .read
            .as_mut()
            .expect("a read is held until it completes");
        let target = self.target.insert(read.target());

        // Ensure there is enough room in the buffer for the read
        assert!(target.len <= target.buf.capacity());
        let entry = opcode::Read::new(
            types::Fd(target.fd),
            target.buf.as_mut_ptr(),
            target.len as u32,
        )
        .offset(target.offset)
        .build();
        if target.use_iowq_thread {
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
        let Read { mut buf, len, .. } = self.target.take().expect("entry ran before complete");
        let res = res.and_then(|bytes_read| {
            if bytes_read as usize != len {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            // SAFETY: the kernel wrote `len` bytes, which `entry` checked are within the capacity
            unsafe { buf.set_len(len) };
            Ok(())
        });
        completion
            .context_mut()
            .push_back((read, Completed { buf, res }));
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::arithmetic_side_effects)]
mod tests {
    use {
        super::*,
        std::{fs::File, io::Write as _, mem, os::fd::AsRawFd},
    };

    const FILE_LEN: usize = 16 * 1024;

    struct TestRead {
        file: File,
        offset: FileSize,
        buffer: Vec<u8>,
        use_iowq_thread: bool,
    }

    impl RingFileRead for TestRead {
        fn target(&mut self) -> Read {
            Read {
                fd: self.file.as_raw_fd(),
                offset: self.offset,
                len: self.buffer.len(),
                buf: mem::take(&mut self.buffer),
                use_iowq_thread: self.use_iowq_thread,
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
    fn wait_for_completed(reader: &mut RingFileReader<TestRead>) -> (TestRead, Completed) {
        loop {
            if let Some(completed) = reader.pop_completed() {
                return completed;
            }
            reader.submit_and_wait(Duration::from_millis(10)).unwrap();
        }
    }

    #[test]
    fn test_read() {
        let file = new_test_file();
        let mut reader = RingFileReader::new(4).unwrap();
        reader
            .push(TestRead {
                file,
                offset: 100,
                buffer: vec![0; 300],
                use_iowq_thread: false,
            })
            .unwrap();

        let (_, completion) = wait_for_completed(&mut reader);
        assert!(completion.res.is_ok());
        assert_eq!(completion.buf, expected_bytes(100, 300));
        assert!(reader.pop_completed().is_none());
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
                buffer: vec![0; 300],
                use_iowq_thread: false,
            })
            .unwrap();
        let (_, completion) = wait_for_completed(&mut reader);
        assert_eq!(
            completion.res.unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );

        // nothing is in the file at its end
        reader
            .push(TestRead {
                file,
                offset: FILE_LEN as FileSize,
                buffer: vec![0; 300],
                use_iowq_thread: false,
            })
            .unwrap();
        let (_, completion) = wait_for_completed(&mut reader);
        assert_eq!(
            completion.res.unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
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
                    buffer: vec![0; READ_LEN],
                    use_iowq_thread: index % 2 == 0,
                })
                .unwrap();
        }

        for _ in 0..NUM_READS {
            let (read, completion) = wait_for_completed(&mut reader);
            assert!(completion.res.is_ok());
            assert_eq!(
                completion.buf,
                expected_bytes(read.offset as usize, READ_LEN)
            );
        }
        assert!(reader.pop_completed().is_none());
    }
}
