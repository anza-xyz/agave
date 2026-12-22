use {
    crate::FileSize,
    agave_io_uring::{Completion, Ring, RingAccess as _, RingOp, io_uring_supported},
    io_uring::{IoUring, opcode, squeue, types},
    log::warn,
    std::{collections::VecDeque, io, os::fd::RawFd, time::Duration},
};

/// Maximum number of iowq workers, which run the reads that set `use_iowq_thread`
const MAX_IOWQ_WORKERS: u32 = 4;

pub struct Read<T> {
    pub fd: RawFd,
    pub offset: FileSize,
    pub len: usize,
    pub buf: Vec<u8>,
    pub use_iowq_thread: bool,
    pub context: T,
}

pub struct Completed<T> {
    pub buf: Vec<u8>,
    pub res: io::Result<()>,
    pub context: T,
}

/// Completed reads with their buffer
type CompletedReads<T> = VecDeque<Completed<T>>;

/// Option so complete can move the context out
struct ReadOp<T>(Option<Read<T>>);

/// Each read is pushed, completes in any order and is then handled in `reap`.
pub struct RingFileReader<T> {
    ring: Ring<CompletedReads<T>, ReadOp<T>>,
}

impl<T> RingFileReader<T> {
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

    /// Queues `read`. It is not sent to the kernel until `submit`. Gives it back when the maximum
    /// number of reads are in flight.
    pub fn try_push(&mut self, read: Read<T>) -> Result<(), Read<T>> {
        self.ring
            .try_push(ReadOp(Some(read)))
            .map_err(|ReadOp(read)| read.expect("a failed read is not taken so the option is some"))
    }

    /// Submits queued reads
    pub fn submit(&mut self) -> io::Result<()> {
        self.ring.submit()
    }

    /// Submits queued reads and waits up to `timeout` for a read to complete
    pub fn submit_and_wait(&mut self, timeout: Duration) -> io::Result<()> {
        self.ring.submit_and_wait(1, Some(timeout)).map(|_| ())
    }

    /// Pops read completions and calls on_read callback. If on_read returns another read,
    /// the new read is enqueued.
    pub fn reap(
        &mut self,
        mut on_read: impl FnMut(Completed<T>) -> Option<Read<T>>,
    ) -> io::Result<()> {
        loop {
            self.ring.process_completions()?;
            let mut pushed_next = false;
            while let Some(completed) = self.ring.context_mut().pop_front() {
                if let Some(next) = on_read(completed) {
                    // the completed read's slot is free, so there is room for the next
                    self.ring
                        .try_push(ReadOp(Some(next)))
                        .ok()
                        .expect("a completed read leaves room for the next");
                    pushed_next = true;
                }
            }
            if !pushed_next {
                return Ok(());
            }
            self.ring.submit()?;
        }
    }

    /// Waits for every read in flight to complete
    pub fn drain(&mut self) -> io::Result<()> {
        self.ring.drain()
    }
}

impl<T> Drop for RingFileReader<T> {
    fn drop(&mut self) {
        // the kernel writes into the reads' buffer, so let them finish before freeing them
        if let Err(err) = self.drain() {
            warn!("ring file reader failed to drain: {err}");
        }
    }
}

impl<T> RingOp<CompletedReads<T>> for ReadOp<T> {
    fn entry(&mut self) -> squeue::Entry {
        let read = self
            .0
            .as_mut()
            .expect("entry is called before complete so the option is some");
        // Ensure there is enough room in the buffer for the read
        assert!(read.len <= read.buf.capacity());
        let entry = opcode::Read::new(types::Fd(read.fd), read.buf.as_mut_ptr(), read.len as u32)
            .offset(read.offset)
            .build();
        if read.use_iowq_thread {
            entry.flags(squeue::Flags::ASYNC)
        } else {
            entry
        }
    }

    fn complete(
        &mut self,
        completion: &mut Completion<CompletedReads<T>, Self>,
        res: io::Result<i32>,
    ) -> io::Result<()> {
        let Read {
            len,
            mut buf,
            context,
            ..
        } = self.0.take().expect("a read completes once");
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
            .push_back(Completed { buf, res, context });
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::arithmetic_side_effects)]
mod tests {
    use {
        super::*,
        std::{fs::File, io::Write as _, os::fd::AsRawFd},
    };

    const FILE_LEN: usize = 16 * 1024;

    /// The `len` bytes a test file holds at `offset`
    fn expected_bytes(offset: usize, len: usize) -> Vec<u8> {
        (offset..offset + len).map(|offset| offset as u8).collect()
    }

    fn new_test_file() -> File {
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(&expected_bytes(0, FILE_LEN)).unwrap();
        file
    }

    /// Takes the reads that completed
    fn collect_completed(reader: &mut RingFileReader<u64>, completed: &mut CompletedReads<u64>) {
        reader
            .reap(|read| {
                completed.push_back(read);
                None
            })
            .unwrap();
    }

    /// Waits for a read to complete
    fn wait_for_completed(
        reader: &mut RingFileReader<u64>,
        completed: &mut CompletedReads<u64>,
    ) -> Completed<u64> {
        loop {
            if let Some(read) = completed.pop_front() {
                return read;
            }
            reader.submit_and_wait(Duration::from_millis(10)).unwrap();
            collect_completed(reader, completed);
        }
    }

    #[test]
    fn test_read() {
        let file = new_test_file();
        let mut reader = RingFileReader::new(4).unwrap();
        let mut completed = VecDeque::new();
        assert!(
            reader
                .try_push(Read {
                    fd: file.as_raw_fd(),
                    offset: 100,
                    len: 300,
                    buf: Vec::with_capacity(300),
                    use_iowq_thread: false,
                    context: 5,
                })
                .is_ok()
        );

        let completion = wait_for_completed(&mut reader, &mut completed);
        assert!(completion.res.is_ok());
        assert_eq!(completion.context, 5);
        assert_eq!(completion.buf, expected_bytes(100, 300));
        assert!(completed.is_empty());
    }

    #[test]
    fn test_read_past_end_of_file() {
        let file = new_test_file();
        let mut reader = RingFileReader::new(4).unwrap();
        let mut completed = VecDeque::new();
        // only the first 100 bytes are in the file
        assert!(
            reader
                .try_push(Read {
                    fd: file.as_raw_fd(),
                    offset: (FILE_LEN - 100) as FileSize,
                    len: 300,
                    buf: Vec::with_capacity(300),
                    use_iowq_thread: false,
                    context: 0,
                })
                .is_ok()
        );
        let completion = wait_for_completed(&mut reader, &mut completed);
        assert_eq!(
            completion.res.unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );

        // nothing is in the file at its end
        assert!(
            reader
                .try_push(Read {
                    fd: file.as_raw_fd(),
                    offset: FILE_LEN as FileSize,
                    len: 1,
                    buf: Vec::with_capacity(300),
                    use_iowq_thread: false,
                    context: 0,
                })
                .is_ok()
        );
        let completion = wait_for_completed(&mut reader, &mut completed);
        assert_eq!(
            completion.res.unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
    }

    #[test]
    fn test_next_read() {
        const READ_LEN: usize = 64;
        let file = new_test_file();
        // room for one read, so the next read takes the slot of the first
        let mut reader = RingFileReader::new(1).unwrap();
        assert!(
            reader
                .try_push(Read {
                    fd: file.as_raw_fd(),
                    offset: 0,
                    len: READ_LEN,
                    buf: Vec::with_capacity(READ_LEN),
                    use_iowq_thread: false,
                    context: 0,
                })
                .is_ok()
        );

        let mut last = None;
        while last.is_none() {
            reader.submit_and_wait(Duration::from_millis(10)).unwrap();
            reader
                .reap(|read| {
                    assert!(read.res.is_ok());
                    if read.context == 1 {
                        last = Some(read);
                        return None;
                    }
                    assert_eq!(read.buf, expected_bytes(0, READ_LEN));
                    // read elsewhere into the same buffer
                    Some(Read {
                        fd: file.as_raw_fd(),
                        offset: 1000,
                        len: READ_LEN,
                        buf: read.buf,
                        use_iowq_thread: false,
                        context: 1,
                    })
                })
                .unwrap();
        }
        assert_eq!(last.unwrap().buf, expected_bytes(1000, READ_LEN));
    }

    #[test]
    fn test_more_reads_than_max_in_flight() {
        const MAX_IN_FLIGHT: u32 = 2;
        const NUM_READS: usize = 16;
        const READ_LEN: usize = 64;
        let file = new_test_file();
        let mut reader = RingFileReader::new(MAX_IN_FLIGHT).unwrap();
        let mut completed = VecDeque::new();
        for index in 0..NUM_READS {
            let mut read = Read {
                fd: file.as_raw_fd(),
                len: READ_LEN,
                offset: (index * READ_LEN) as FileSize,
                buf: Vec::with_capacity(READ_LEN),
                use_iowq_thread: index % 2 == 0,
                context: (index * READ_LEN) as u64,
            };
            // wait for a completion once `MAX_IN_FLIGHT` reads are in flight
            while let Err(full) = reader.try_push(read) {
                read = full;
                reader.submit_and_wait(Duration::from_millis(10)).unwrap();
                collect_completed(&mut reader, &mut completed);
            }
        }

        for _ in 0..NUM_READS {
            let completion = wait_for_completed(&mut reader, &mut completed);
            assert!(completion.res.is_ok());
            assert_eq!(
                completion.buf,
                expected_bytes(completion.context as usize, READ_LEN)
            );
        }
        assert!(completed.is_empty());
    }
}
