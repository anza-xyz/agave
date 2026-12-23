use {
    crate::slab::FixedSlab,
    io_uring::{
        IoUring, cqueue, squeue,
        types::{SubmitArgs, Timespec},
    },
    log::error,
    smallvec::{SmallVec, smallvec},
    std::{io, os::fd::RawFd, time::Duration},
};

/// Trait for accessing the context and pushing operations to the [Ring].
///
/// Enables generic operations on [Ring] or [Completion].
pub trait RingAccess {
    type Context;
    type Operation;

    /// Returns a reference to the context value stored in a [Ring].
    fn context(&self) -> &Self::Context;

    /// Returns a mutable reference to the context value stored in a [Ring].
    fn context_mut(&mut self) -> &mut Self::Context;

    /// Pushes an operation for execution in io_uring.
    ///
    /// Once completed, [RingOp::complete] will be called with the result.
    ///
    /// Note that the exact moment the operation is submitted to the kernel is implementation
    /// specific.
    fn push(&mut self, op: Self::Operation) -> io::Result<()>;
}

/// An io_uring instance.
///
/// On drop, the ring waits for the operations in flight to prevent kernel writes into freed
/// memory of the operations, the context or the owner. If the wait fails, the process aborts.
pub struct Ring<T, E: RingOp<T>> {
    ring: IoUring,
    entries: FixedSlab<E>,
    context: T,
}

impl<T, E: RingOp<T>> Ring<T, E> {
    /// Creates a new ring with the provided io_uring instance and context.
    ///
    /// The context `T` is a user defined value that will be passed to entries `E` once they
    /// complete. This value can be used to update state or perform additional actions as operations
    /// complete asynchronously.
    pub fn new(ring: IoUring, ctx: T) -> Self {
        Self {
            entries: FixedSlab::with_capacity(ring.params().cq_entries() as usize),
            ring,
            context: ctx,
        }
    }

    /// Registers in-memory fixed buffers for I/O with the kernel.
    ///
    /// # Safety
    ///
    /// Callers must ensure that the iov_base and iov_len values are valid and will be valid until
    /// buffers are unregistered or the ring destroyed, otherwise undefined behaviour may occur.
    ///
    /// See
    /// [Submitter::register_buffers](https://docs.rs/io-uring/0.6.3/io_uring/struct.Submitter.html#method.register_buffers).
    pub unsafe fn register_buffers(&self, iovecs: &[libc::iovec]) -> io::Result<()> {
        unsafe { self.ring.submitter().register_buffers(iovecs) }
    }

    /// Registers file descriptors as fixed for I/O with the kernel.
    ///
    /// Operations may then use `types::Fixed(index)` for index in `fds` to refer to the
    /// registered file descriptor.
    ///
    /// `-1` values can be used as slots for kernel managed fixed file descriptors (created by
    /// open operation).
    pub fn register_files(&self, fds: &[RawFd]) -> io::Result<()> {
        self.ring.submitter().register_files(fds)
    }

    /// Submits all pending operations to the kernel.
    ///
    /// If the ring can't accept any more submissions because the completion
    /// queue is full, this will process completions and retry until the
    /// submissions are accepted.
    ///
    /// See also [Ring::process_completions].
    pub fn submit(&mut self) -> io::Result<()> {
        self.submit_and_wait(0, None).map(|_| ())
    }

    /// Submits all pending operations to the kernel and waits for completions.
    ///
    /// If no `timeout` is passed this will block until `want` completions are available. If a
    /// timeout is passed, this will block until `want` completions are available or the timeout is
    /// reached.
    ///
    /// Returns the number of completions received.
    pub fn submit_and_wait(&mut self, want: usize, timeout: Option<Duration>) -> io::Result<usize> {
        let mut args = SubmitArgs::new();
        let ts;
        if let Some(timeout) = timeout {
            ts = Timespec::from(timeout);
            args = args.timespec(&ts);
        }

        loop {
            match self.ring.submitter().submit_with_args(want, &args) {
                Ok(n) => return Ok(n),
                Err(e) if e.raw_os_error() == Some(libc::ETIME) => return Ok(0),
                Err(e) if e.raw_os_error() == Some(libc::EBUSY) => {
                    // the completion queue is full, process completions and retry
                    self.process_completions()?;
                    continue;
                }
                Err(e) if e.raw_os_error() == Some(libc::EINTR) => return Ok(0),
                Err(e) => return Err(e),
            }
        }
    }

    /// Processes completions from the kernel.
    ///
    /// This will process all completions currently available in the completion
    /// queue and invoke [RingOp::complete] for each completed operation.
    pub fn process_completions(&mut self) -> io::Result<()> {
        let mut completion = self.ring.completion();
        let mut new_entries = smallvec![];
        while let Some(cqe) = completion.next() {
            let completed_key = cqe.user_data() as usize;
            let mut comp_ctx = Completion {
                context: &mut self.context,
                new_entries,
            };
            // Remove entries without follow-up CQEs before `complete` can panic.
            let mut removed;
            let entry = if cqueue::more(cqe.flags()) {
                self.entries.get_mut(completed_key).unwrap()
            } else {
                removed = self.entries.remove(completed_key);
                &mut removed
            };
            let result = entry.result(cqe.result());
            entry.complete(&mut comp_ctx, result)?;
            new_entries = std::mem::take(&mut comp_ctx.new_entries);
            if !new_entries.is_empty() {
                completion.sync();
                drop(completion);
                for new_entry in new_entries.drain(..) {
                    self.push(new_entry)?;
                }
                completion = self.ring.completion();
            }
        }

        Ok(())
    }

    /// Drains the ring.
    ///
    /// This will submit all pending operations to the kernel and process all
    /// completions until the ring is empty. The drain continues after an operation error and
    /// returns the first error after the ring is empty.
    pub fn drain(&mut self) -> io::Result<()> {
        let mut first_err = None;
        loop {
            if let Err(err) = self.process_completions() {
                first_err.get_or_insert(err);
                continue;
            }

            if self.entries.is_empty() {
                break;
            }
            self.submit_and_wait_for_any()?;
        }

        first_err.map_or(Ok(()), Err)
    }

    /// Waits for the operations in flight and drops them without [RingOp::complete].
    fn reap(&mut self) -> io::Result<()> {
        while !self.entries.is_empty() {
            self.submit_and_wait_for_any()?;
            for cqe in self.ring.completion() {
                if !cqueue::more(cqe.flags()) {
                    self.entries.remove(cqe.user_data() as usize);
                }
            }
        }
        Ok(())
    }

    /// Submits pending operations and waits a short time for a completion.
    fn submit_and_wait_for_any(&mut self) -> io::Result<()> {
        let timeout = Timespec::from(Duration::from_millis(10));
        let args = SubmitArgs::new().timespec(&timeout);
        // The caller processes completions and waits again after a temporary error.
        if let Err(e) = self.ring.submitter().submit_with_args(1, &args)
            && !matches!(
                e.raw_os_error(),
                Some(libc::ETIME | libc::EINTR | libc::EAGAIN | libc::EBUSY)
            )
        {
            return Err(e);
        }
        Ok(())
    }
}

impl<T, E: RingOp<T>> Drop for Ring<T, E> {
    fn drop(&mut self) {
        // Abort on failure, because the kernel can still write into buffers of ops in flight.
        if let Err(err) = self.reap() {
            error!("drop failed, {} ops in flight: {err}", self.entries.len());
            std::process::abort();
        }
    }
}

/// Trait for operations that can be submitted to a [Ring].
pub trait RingOp<T> {
    fn entry(&mut self) -> squeue::Entry;
    fn complete(&mut self, ctx: &mut Completion<T, Self>, res: io::Result<i32>) -> io::Result<()>
    where
        Self: Sized;
    fn result(&self, res: i32) -> io::Result<i32> {
        if res < 0 {
            Err(io::Error::from_raw_os_error(res.wrapping_neg()))
        } else {
            Ok(res)
        }
    }
}

/// Context object passed to [RingOp::complete].
pub struct Completion<'a, T, E: RingOp<T>> {
    // Give new_entries a stack size of 2 to avoid heap allocations in the common case where only
    // one or two ops are queued from a completion handler.
    //
    // It's common to want to queue some extra work after a completion, for instance if you've
    // completed a read and want to close the file descriptor, or if you're doing chained operations
    // and want to push the next one. It's less common to want to queue many operations.
    new_entries: SmallVec<[E; 2]>,
    context: &'a mut T,
}

impl<T, E: RingOp<T>> RingAccess for Ring<T, E> {
    type Context = T;
    type Operation = E;

    fn context(&self) -> &T {
        &self.context
    }

    fn context_mut(&mut self) -> &mut T {
        &mut self.context
    }

    /// Pushes an operation to the submission queue.
    ///
    /// Note that the operation is not submitted to the kernel until [Ring::submit] is called. If
    /// the submission queue is full, submit will be called internally to make room for the new
    /// operation.
    ///
    /// See also [Ring::submit].
    fn push(&mut self, op: E) -> io::Result<()> {
        // Make room in both `entries` and the submission queue, so both update together.
        loop {
            self.process_completions()?;

            if self.entries.is_full() {
                // if the entries slab is full, we need to submit and poll
                // completions to make room
                self.submit_and_wait(1, None)?;
            } else if self.ring.submission().is_full() {
                self.submit()?;
            } else {
                break;
            }
        }
        let key = self.entries.insert(op);
        let entry = self.entries.get_mut(key).unwrap().entry();
        let entry = entry.user_data(key as u64);
        // Safety: the entry is stored in self.entries and guaranteed to be valid for the lifetime
        // of the operation. E implementations must still ensure that the entry
        // remains valid until the last E::complete call.
        unsafe { self.ring.submission().push(&entry) }
            .expect("the submission queue must still have the room made above");

        Ok(())
    }
}

impl<T, E: RingOp<T>> RingAccess for Completion<'_, T, E> {
    type Context = T;
    type Operation = E;

    fn context(&self) -> &T {
        self.context
    }

    fn context_mut(&mut self) -> &mut T {
        self.context
    }

    /// This can be used to push new operations from within [RingOp::complete].
    ///
    /// Note that the operations are buffered until completion is finished and then pushed
    /// to the parent [Ring].
    fn push(&mut self, op: E) -> io::Result<()> {
        self.new_entries.push(op);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        io_uring::opcode,
        std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };

    type OnComplete = fn() -> io::Result<()>;

    /// Counts its completion in the ring context, then runs its `OnComplete`
    struct NopOp(OnComplete);

    impl RingOp<Arc<AtomicUsize>> for NopOp {
        fn entry(&mut self) -> squeue::Entry {
            opcode::Nop::new().build()
        }

        fn complete(
            &mut self,
            ctx: &mut Completion<Arc<AtomicUsize>, Self>,
            _: io::Result<i32>,
        ) -> io::Result<()> {
            ctx.context().fetch_add(1, Ordering::Relaxed);
            (self.0)()
        }
    }

    fn new_ring(ops: &[OnComplete]) -> (Ring<Arc<AtomicUsize>, NopOp>, Arc<AtomicUsize>) {
        let completed = Arc::new(AtomicUsize::new(0));
        let mut ring = Ring::new(IoUring::new(4).unwrap(), Arc::clone(&completed));
        for &op in ops {
            ring.push(NopOp(op)).unwrap();
        }
        (ring, completed)
    }

    #[test]
    fn test_drop_reaps_unsubmitted_op_without_complete() {
        let (ring, completed) = new_ring(&[|| Ok(())]);
        drop(ring);
        assert_eq!(completed.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn test_push_error_leaves_no_unsubmitted_entry() {
        let fail: OnComplete = || Err(io::Error::other("op failed"));
        let (mut ring, completed) = new_ring(&[fail; 4]);
        assert!(ring.push(NopOp(|| Ok(()))).is_err());
        assert!(ring.drain().is_err());
        assert_eq!(completed.load(Ordering::Relaxed), 4);
    }

    #[test]
    fn test_drain_continues_past_op_error() {
        let (mut ring, completed) = new_ring(&[|| Err(io::Error::other("op failed")), || Ok(())]);
        assert!(ring.drain().is_err());
        assert_eq!(completed.load(Ordering::Relaxed), 2);
    }

    #[test]
    #[should_panic(expected = "op panicked")]
    fn test_drop_after_panic_in_complete() {
        let (mut ring, _) = new_ring(&[|| panic!("op panicked"), || Ok(())]);
        ring.drain().unwrap();
    }
}
