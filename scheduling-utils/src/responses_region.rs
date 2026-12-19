use {
    agave_scheduler_bindings::{
        CheckResponseRegion, ExecutionResponseRegion,
        worker_message_types::{CheckResponse, ExecutionResponse},
    },
    rts_alloc::Allocator,
    std::ptr::NonNull,
};

/// Prepare an [`ExecutionResponseRegion`] with [`ExecutionResponse`].
pub fn execution_responses_from_iter(
    allocator: &Allocator,
    iter: impl ExactSizeIterator<Item = ExecutionResponse>,
) -> Option<ExecutionResponseRegion> {
    Some(reserve_execution_responses(allocator, iter.len())?.fill(iter))
}

/// Prepare a [`CheckResponseRegion`] with [`CheckResponse`].
pub fn resolve_responses_from_iter(
    allocator: &Allocator,
    iter: impl ExactSizeIterator<Item = CheckResponse>,
) -> Option<CheckResponseRegion> {
    Some(reserve_check_responses(allocator, iter.len())?.fill(iter))
}

/// Reserve space for [`ExecutionResponse`]s, to be written by [`ReservedResponses::fill`].
pub fn reserve_execution_responses(
    allocator: &Allocator,
    count: usize,
) -> Option<ReservedResponses<'_, ExecutionResponse>> {
    ReservedResponses::new(allocator, count)
}

/// Reserve space for [`CheckResponse`]s, to be written by [`ReservedResponses::fill`].
pub fn reserve_check_responses(
    allocator: &Allocator,
    count: usize,
) -> Option<ReservedResponses<'_, CheckResponse>> {
    ReservedResponses::new(allocator, count)
}

/// An allocated, not yet written response array. Freed on drop unless filled.
pub struct ReservedResponses<'a, T> {
    allocator: &'a Allocator,
    ptr: NonNull<T>,
    offset: usize,
    count: usize,
}

impl<'a, T> ReservedResponses<'a, T> {
    fn new(allocator: &'a Allocator, count: usize) -> Option<Self> {
        let (ptr, offset) = allocate_response_region(allocator, count)?;
        Some(Self {
            allocator,
            ptr,
            offset,
            count,
        })
    }

    fn write(self, iter: impl ExactSizeIterator<Item = T>) -> (u8, usize) {
        assert_eq!(iter.len(), self.count);
        write_responses(self.ptr, iter);
        let parts = (self.count as u8, self.offset);
        core::mem::forget(self);
        parts
    }
}

impl<T> Drop for ReservedResponses<'_, T> {
    fn drop(&mut self) {
        // SAFETY: `ptr` was allocated from `allocator` and has not been handed out.
        unsafe { self.allocator.free(self.ptr.cast()) };
    }
}

impl ReservedResponses<'_, ExecutionResponse> {
    pub fn fill(
        self,
        iter: impl ExactSizeIterator<Item = ExecutionResponse>,
    ) -> ExecutionResponseRegion {
        let (num_transaction_responses, transaction_responses_offset) = self.write(iter);
        ExecutionResponseRegion {
            num_transaction_responses,
            transaction_responses_offset,
        }
    }
}

impl ReservedResponses<'_, CheckResponse> {
    pub fn fill(self, iter: impl ExactSizeIterator<Item = CheckResponse>) -> CheckResponseRegion {
        let (num_transaction_responses, transaction_responses_offset) = self.write(iter);
        CheckResponseRegion {
            num_transaction_responses,
            transaction_responses_offset,
        }
    }
}

/// Allocate a response region.
fn allocate_response_region<T: Sized>(
    allocator: &Allocator,
    num_transaction_responses: usize,
) -> Option<(NonNull<T>, usize)> {
    let size = num_transaction_responses.wrapping_mul(core::mem::size_of::<T>());
    let response_ptr = allocator.allocate(size as u32)?.cast::<T>();
    debug_assert!(
        response_ptr.is_aligned(),
        "allocator should guarantee alignment for the response types of interest"
    );

    // SAFETY: `response_ptr` was allocated from the allocator.
    let transaction_responses_offset = unsafe { allocator.offset(response_ptr.cast()) };

    Some((response_ptr, transaction_responses_offset))
}

fn write_responses<T: Sized>(response_ptr: NonNull<T>, iter: impl ExactSizeIterator<Item = T>) {
    for (index, response) in iter.enumerate() {
        // SAFETY: `response_ptr` is sufficiently sized to fit the response vector.
        unsafe { response_ptr.add(index).write(response) };
    }
}

#[derive(Debug)]
pub struct CheckResponsesPtr {
    ptr: NonNull<CheckResponse>,
    count: usize,
}

impl CheckResponsesPtr {
    /// Constructions a [`CheckResponsesPtr`] from raw parts.
    ///
    /// # Safety
    ///
    /// - `ptr` must be valid for reads.
    /// - `count` must be accurate (in number of responses) and not overrun the end of `ptr`.
    ///
    /// # Note
    ///
    /// If you are trying to construct a pointer for use by Agave, you almost certainly want to use
    /// [`Self::from_transaction_response_region`].
    pub unsafe fn from_raw_parts(ptr: NonNull<CheckResponse>, count: usize) -> Self {
        Self { ptr, count }
    }

    /// Constructs the pointer from a [`CheckResponseRegion`].
    ///
    /// # Safety
    ///
    /// - The allocation pointed to by this region must be valid and not previously freed.
    pub unsafe fn from_transaction_response_region(
        transaction_response_region: &CheckResponseRegion,
        allocator: &Allocator,
    ) -> Self {
        Self {
            // SAFETY: `transaction_response_region.transaction_responses_offset` was allocated by `allocator`.
            ptr: unsafe {
                allocator.ptr_from_offset(transaction_response_region.transaction_responses_offset)
            }
            .cast(),
            count: transaction_response_region.num_transaction_responses as usize,
        }
    }

    /// The number of responses in this batch.
    pub const fn len(&self) -> usize {
        self.count
    }

    /// Whether the batch is empty.
    pub const fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Iterate the responses within the batch.
    pub fn iter(&self) -> impl Iterator<Item = &CheckResponse> {
        unsafe { core::slice::from_raw_parts(self.ptr.as_ptr(), self.count) }.iter()
    }

    /// Free the batch's allocation.
    ///
    /// # Safety
    ///
    /// - `Self` must be exclusively owned.
    pub unsafe fn free(self, allocator: &Allocator) {
        unsafe { allocator.free(self.ptr.cast()) }
    }
}

#[derive(Debug)]
pub struct ExecutionResponsesPtr {
    ptr: NonNull<ExecutionResponse>,
    count: usize,
}

impl ExecutionResponsesPtr {
    /// Constructions a [`ExecutionResponsesPtr`] from raw parts.
    ///
    /// # Safety
    ///
    /// - `ptr` must be valid for reads.
    /// - `count` must be accurate (in number of responses) and not overrun the end of `ptr`.
    ///
    /// # Note
    ///
    /// If you are trying to construct a pointer for use by Agave, you almost certainly want to use
    /// [`Self::from_transaction_response_region`].
    pub unsafe fn from_raw_parts(ptr: NonNull<ExecutionResponse>, count: usize) -> Self {
        Self { ptr, count }
    }

    /// Constructs the pointer from an [`ExecutionResponseRegion`].
    ///
    /// # Safety
    ///
    /// - The allocation pointed to by this region must be valid and not previously freed.
    pub unsafe fn from_transaction_response_region(
        transaction_response_region: &ExecutionResponseRegion,
        allocator: &Allocator,
    ) -> Self {
        Self {
            // SAFETY: `transaction_response_region.transaction_responses_offset` was allocated by `allocator`.
            ptr: unsafe {
                allocator.ptr_from_offset(transaction_response_region.transaction_responses_offset)
            }
            .cast(),
            count: transaction_response_region.num_transaction_responses as usize,
        }
    }

    /// The number of responses in this batch.
    pub const fn len(&self) -> usize {
        self.count
    }

    /// Whether the batch is empty.
    pub const fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Iterate the responses within the batch.
    pub fn iter(&self) -> impl Iterator<Item = &ExecutionResponse> {
        unsafe { core::slice::from_raw_parts(self.ptr.as_ptr(), self.count) }.iter()
    }

    /// Free the batch's allocation.
    ///
    /// # Safety
    ///
    /// - `Self` must be exclusively owned.
    pub unsafe fn free(self, allocator: &Allocator) {
        unsafe { allocator.free(self.ptr.cast()) }
    }
}
