#[cfg(feature = "dev-context-only-utils")]
use crate::DEFAULT_INSTRUCTION_COMPUTE_UNIT_LIMIT;
#[cfg(not(any(target_arch = "bpf", target_arch = "sbf")))]
use {
    crate::{
        DropOnBailOut, IndexOfAccount, MAX_ACCOUNT_DATA_GROWTH_PER_TRANSACTION,
        MAX_ACCOUNT_DATA_LEN, MAX_ACCOUNTS_PER_INSTRUCTION, MAX_ACCOUNTS_PER_TRANSACTION,
        MAX_CALL_DEPTH,
        instruction::{InstructionContext, InstructionFrame},
        transaction_accounts::{KeyedAccountSharedData, TransactionAccounts},
        vm_addresses::{
            GUEST_INSTRUCTION_ACCOUNT_BASE_ADDRESS, GUEST_INSTRUCTION_DATA_BASE_ADDRESS,
            GUEST_REGION_SIZE, RETURN_DATA_SCRATCHPAD,
        },
    },
    solana_account::{AccountSharedData, ReadableAccount, WritableAccount},
    solana_instruction_error::InstructionError,
    solana_instructions_sysvar as instructions,
    solana_rent::Rent,
    solana_sbpf::{
        ebpf::MM_STACK_START,
        memory_region::{AccessType, AccessViolationHandler, MemoryRegion},
        vm::ContextObject,
    },
    std::{borrow::Cow, cell::Cell, rc::Rc},
};
use {
    crate::{instruction_accounts::InstructionAccount, vm_slice::VmSlice},
    solana_pubkey::Pubkey,
};

#[derive(Debug)]
pub struct ComputeMeter(Cell<u64>);

impl ComputeMeter {
    /// Consume compute units
    pub fn consume_unchecked(&self, amount: u64) {
        let compute_meter = self.0.get();
        self.0.set(compute_meter.saturating_sub(amount));
    }

    /// Consume compute units and check for ComputationalBudgetExceeded
    pub fn consume_checked(&self, amount: u64) -> Result<(), Box<dyn std::error::Error>> {
        let compute_meter = self.0.get();
        let exceeded = compute_meter < amount;
        self.0.set(compute_meter.saturating_sub(amount));
        if exceeded {
            return Err(Box::new(InstructionError::ComputationalBudgetExceeded));
        }
        Ok(())
    }

    /// Set compute units
    ///
    /// Only use for tests and benchmarks
    #[cfg(feature = "dev-context-only-utils")]
    pub fn mock_set_remaining(&self, remaining: u64) {
        self.0.set(remaining);
    }

    /// Returns the remaining compute units
    pub fn get_remaining(&self) -> u64 {
        self.0.get()
    }

    /// Construct from compute units
    pub fn new(remaining: u64) -> Self {
        Self(Cell::new(remaining))
    }
}

/// Used only in fn `take_instruction_trace` for deconstructing TransactionContext
pub type InstructionTrace<'ix_data> = (
    Vec<InstructionFrame>,
    Vec<Box<[InstructionAccount]>>,
    Vec<Cow<'ix_data, [u8]>>,
);

/// This data structure is shared with programs in ABIv2, providing information about the
/// transaction metadata.
///
/// Modifications without a feature gate and proper versioning might break programs.
#[repr(C)]
#[derive(Debug)]
struct TransactionFrame {
    /// Pubkey of the last program to write to the return data scratchpad
    return_data_pubkey: Pubkey,
    return_data_scratchpad: VmSlice<u8>,
    /// Scratchpad for programs to write CPI instruction data
    pub cpi_data_scratchpad: VmSlice<u8>,
    /// Scratchpad for programs to write CPI accounts
    pub cpi_accounts_scratchpad: VmSlice<InstructionAccount>,
    /// Index of current executing instruction
    current_executing_instruction: u16,
    /// Number of instructions in the instruction trace (including top level and CPIs)
    total_number_of_instructions_in_trace: u16,
    /// Number of CPIs in the instruction trace
    number_of_cpis_in_trace: u16,
    /// Number of transaction accounts
    number_of_transaction_accounts: u16,
}

#[cfg(not(any(target_arch = "sbf", target_arch = "bpf")))]
impl TransactionFrame {
    fn configure_cpi(&mut self) {
        self.total_number_of_instructions_in_trace =
            self.total_number_of_instructions_in_trace.saturating_add(1);
        let next_data_ptr = self
            .cpi_data_scratchpad
            .ptr()
            .saturating_add(GUEST_REGION_SIZE);
        self.cpi_data_scratchpad = VmSlice::new(next_data_ptr, 0);
        let next_accounts_ptr = self
            .cpi_accounts_scratchpad
            .ptr()
            .saturating_add(GUEST_REGION_SIZE);
        self.cpi_accounts_scratchpad = VmSlice::new(next_accounts_ptr, 0);
    }
}

/// Loaded transaction shared between runtime and programs.
///
/// This context is valid for the entire duration of a transaction being processed.
#[derive(Debug)]
#[cfg(not(any(target_arch = "bpf", target_arch = "sbf")))]
pub struct TransactionContext<'ix_data> {
    pub(crate) accounts: Rc<TransactionAccounts>,
    instruction_stack_capacity: usize,
    instruction_trace_capacity: usize,
    instruction_stack: Vec<usize>,
    instruction_trace: Vec<InstructionFrame>,
    transaction_frame: TransactionFrame,
    return_data_bytes: Vec<u8>,
    next_top_level_instruction_index: usize,
    /// Instruction compute meter, for tracking compute units consumed against
    /// the designated compute budget during program execution.
    #[cfg(not(target_os = "solana"))]
    pub compute_meter: ComputeMeter,
    #[cfg(not(target_os = "solana"))]
    pub(crate) lamports_delta: Cell<i128>,
    #[cfg(not(target_os = "solana"))]
    pub(crate) rent: Rent,
    /// This is an account deduplication map that maps index_in_transaction to index_in_instruction
    /// Usage: dedup_map[index_in_transaction] = index_in_instruction
    /// Each entry in `deduplication_maps` represents the deduplication map for each instruction.
    deduplication_maps: Vec<Box<[u8]>>,
    /// Each entry in `instruction_accounts` represents the array of accounts for each instruction.
    instruction_accounts: Vec<Box<[InstructionAccount]>>,
    /// Each entry in `instruction_data` represents the data for instruction at the corresponding
    /// index.
    instruction_data: Vec<Cow<'ix_data, [u8]>>,
}

#[cfg(not(any(target_arch = "bpf", target_arch = "sbf")))]
impl<'ix_data> TransactionContext<'ix_data> {
    /// Constructs a new TransactionContext
    pub fn new_with_feature_flags(
        transaction_accounts: Vec<KeyedAccountSharedData>,
        rent: Rent,
        instruction_stack_capacity: usize,
        instruction_trace_capacity: usize,
        number_of_top_level_instructions: usize,
        compute_meter: ComputeMeter,
        drop_on_bail_out: DropOnBailOut,
    ) -> Self {
        let transaction_frame = TransactionFrame {
            return_data_pubkey: Pubkey::default(),
            return_data_scratchpad: VmSlice::new(RETURN_DATA_SCRATCHPAD, 0),
            cpi_data_scratchpad: VmSlice::new(
                GUEST_INSTRUCTION_DATA_BASE_ADDRESS.saturating_add(
                    GUEST_REGION_SIZE.saturating_mul(number_of_top_level_instructions as u64),
                ),
                0,
            ),
            cpi_accounts_scratchpad: VmSlice::new(
                GUEST_INSTRUCTION_ACCOUNT_BASE_ADDRESS.saturating_add(
                    GUEST_REGION_SIZE.saturating_mul(number_of_top_level_instructions as u64),
                ),
                0,
            ),
            current_executing_instruction: 0,
            total_number_of_instructions_in_trace: number_of_top_level_instructions as u16,
            number_of_cpis_in_trace: 0,
            number_of_transaction_accounts: transaction_accounts.len() as u16,
        };

        // We need an extra space for the placeholder, so we avoid relocations.
        let mut instruction_trace =
            Vec::with_capacity(instruction_trace_capacity.saturating_add(1));
        instruction_trace.resize_with(
            number_of_top_level_instructions.saturating_add(1),
            InstructionFrame::default,
        );

        Self {
            accounts: Rc::new(TransactionAccounts::new_with_feature_flags(
                transaction_accounts,
                drop_on_bail_out,
            )),
            instruction_stack_capacity,
            instruction_trace_capacity,
            instruction_stack: Vec::with_capacity(instruction_stack_capacity),
            instruction_trace,
            return_data_bytes: Vec::new(),
            transaction_frame,
            next_top_level_instruction_index: 0,
            compute_meter,
            lamports_delta: Cell::new(0),
            rent,
            instruction_accounts: Vec::with_capacity(instruction_trace_capacity),
            deduplication_maps: Vec::with_capacity(instruction_trace_capacity),
            instruction_data: Vec::with_capacity(instruction_trace_capacity),
        }
    }

    /// Constructs a new TransactionContext with all features active
    #[cfg(feature = "dev-context-only-utils")]
    pub fn new(
        transaction_accounts: Vec<KeyedAccountSharedData>,
        rent: Rent,
        instruction_stack_capacity: usize,
        instruction_trace_capacity: usize,
        number_of_top_level_instructions: usize,
    ) -> Self {
        Self::new_with_feature_flags(
            transaction_accounts,
            rent,
            instruction_stack_capacity,
            instruction_trace_capacity,
            number_of_top_level_instructions,
            ComputeMeter::new(DEFAULT_INSTRUCTION_COMPUTE_UNIT_LIMIT as u64),
            DropOnBailOut::Disabled,
        )
    }

    /// Used in mock_process_instruction
    pub fn deconstruct_without_keys(self) -> Result<Vec<AccountSharedData>, InstructionError> {
        if !self.instruction_stack.is_empty() {
            return Err(InstructionError::CallDepth);
        }

        let accounts = Rc::try_unwrap(self.accounts)
            .expect("transaction_context.accounts has unexpected outstanding refs")
            .deconstruct_into_account_shared_data();

        Ok(accounts)
    }

    pub(crate) fn add_lamports_delta(&self, balance: i128) -> Result<(), InstructionError> {
        let delta = self.lamports_delta.get();
        self.lamports_delta.set(
            delta
                .checked_add(balance)
                .ok_or(InstructionError::ArithmeticOverflow)?,
        );
        Ok(())
    }

    pub fn accounts(&self) -> &Rc<TransactionAccounts> {
        &self.accounts
    }

    /// Returns the total number of accounts loaded in this Transaction
    pub fn get_number_of_accounts(&self) -> IndexOfAccount {
        self.accounts.len() as IndexOfAccount
    }

    /// Searches for an account by its key
    pub fn get_key_of_account_at_index(
        &self,
        index_in_transaction: IndexOfAccount,
    ) -> Result<&Pubkey, InstructionError> {
        self.accounts
            .account_key(index_in_transaction)
            .ok_or(InstructionError::MissingAccount)
    }

    /// Searches for an account by its key
    pub fn find_index_of_account(&self, pubkey: &Pubkey) -> Option<IndexOfAccount> {
        self.accounts
            .account_keys_iter()
            .position(|key| key == pubkey)
            .map(|index| index as IndexOfAccount)
    }

    /// Gets the max length of the instruction trace
    pub fn get_instruction_trace_capacity(&self) -> usize {
        self.instruction_trace_capacity
    }

    /// Returns the instruction trace length.
    ///
    /// Not counting the last empty instruction which is always pre-reserved for the next instruction.
    pub fn get_instruction_trace_length(&self) -> usize {
        self.instruction_trace.len().saturating_sub(1)
    }

    /// Gets a view on an instruction by its index in the trace
    pub fn get_instruction_context_at_index_in_trace(
        &self,
        index_in_trace: usize,
    ) -> Result<InstructionContext<'_, '_>, InstructionError> {
        let instruction = self
            .instruction_trace
            .get(index_in_trace)
            .ok_or(InstructionError::CallDepth)?;

        // These commands will return a default empty slice if we are retrieving an instruction
        // that hasn't been configured yet.
        let instruction_accounts = self
            .instruction_accounts
            .get(index_in_trace)
            .map(|item| item.as_ref())
            .unwrap_or_default();
        let dedup_map = self
            .deduplication_maps
            .get(index_in_trace)
            .map(|item| item.as_ref())
            .unwrap_or_default();
        let instruction_data = self
            .instruction_data
            .get(index_in_trace)
            .map(|item| item.as_ref())
            .unwrap_or_default();
        Ok(InstructionContext {
            transaction_context: self,
            index_in_trace,
            nesting_level: instruction.nesting_level as usize,
            program_account_index_in_tx: instruction.program_account_index_in_tx as IndexOfAccount,
            instruction_accounts,
            dedup_map,
            instruction_data,
            index_of_caller_instruction: instruction.index_of_caller_instruction as usize,
        })
    }

    /// Gets a view on the instruction by its nesting level in the stack
    pub fn get_instruction_context_at_nesting_level(
        &self,
        nesting_level: usize,
    ) -> Result<InstructionContext<'_, '_>, InstructionError> {
        let index_in_trace = *self
            .instruction_stack
            .get(nesting_level)
            .ok_or(InstructionError::CallDepth)?;
        let instruction_context = self.get_instruction_context_at_index_in_trace(index_in_trace)?;
        debug_assert_eq!(instruction_context.nesting_level, nesting_level);
        Ok(instruction_context)
    }

    /// Gets the max height of the instruction stack
    pub fn get_instruction_stack_capacity(&self) -> usize {
        self.instruction_stack_capacity
    }

    /// Gets instruction stack height, top-level instructions are height
    /// `solana_instruction::TRANSACTION_LEVEL_STACK_HEIGHT`
    pub fn get_instruction_stack_height(&self) -> usize {
        self.instruction_stack.len()
    }

    /// Returns the index in the instruction trace of the current executing instruction
    pub fn get_current_instruction_index(&self) -> Result<usize, InstructionError> {
        self.instruction_stack
            .last()
            .copied()
            .ok_or(InstructionError::CallDepth)
    }

    /// Returns a view on the current instruction
    pub fn get_current_instruction_context(
        &self,
    ) -> Result<InstructionContext<'_, '_>, InstructionError> {
        let index_in_trace = self.get_current_instruction_index()?;
        self.get_instruction_context_at_index_in_trace(index_in_trace)
    }

    /// Returns a view on the next instruction. This function assumes it has already been
    /// configured with the correct values in `prepare_next_instruction` or
    /// `prepare_next_top_level_instruction`
    pub fn get_next_instruction_context(
        &self,
    ) -> Result<InstructionContext<'_, '_>, InstructionError> {
        let index_in_trace = if self.instruction_stack.is_empty() {
            self.next_top_level_instruction_index
        } else {
            self.instruction_trace
                .len()
                .checked_sub(1)
                .ok_or(InstructionError::CallDepth)?
        };
        self.get_instruction_context_at_index_in_trace(index_in_trace)
    }

    /// Configures an instruction at a specific index in trace.
    pub fn configure_instruction_at_index(
        &mut self,
        instruction_index: usize,
        program_index: IndexOfAccount,
        instruction_accounts: Vec<InstructionAccount>,
        deduplication_map: Vec<u8>,
        instruction_data: Cow<'ix_data, [u8]>,
        caller_index: Option<u16>,
    ) -> Result<(), InstructionError> {
        // The deduplication map reserves u8::MAX for an absent account, and
        // the SBF parameter ABI reserves it as the non-duplicate marker.
        if instruction_accounts.len() > MAX_ACCOUNTS_PER_INSTRUCTION {
            return Err(InstructionError::MaxAccountsExceeded);
        }

        debug_assert_eq!(
            deduplication_map.len(),
            usize::from(self.get_number_of_accounts()).min(MAX_ACCOUNTS_PER_TRANSACTION)
        );

        let instruction = self
            .instruction_trace
            .get_mut(instruction_index)
            .ok_or(InstructionError::MaxInstructionTraceLengthExceeded)?;

        // If we have a parent index, then we are dealing with a CPI.
        if let Some(caller_index) = caller_index {
            instruction.index_of_caller_instruction = caller_index;
            self.transaction_frame.configure_cpi();
        }

        instruction.program_account_index_in_tx = program_index;
        instruction.configure_vm_slices(
            instruction_index as u64,
            instruction_accounts.len(),
            instruction_data.len() as u64,
        );
        self.deduplication_maps
            .push(deduplication_map.into_boxed_slice());
        self.instruction_accounts
            .push(instruction_accounts.into_boxed_slice());
        self.instruction_data.push(instruction_data);
        Ok(())
    }

    fn deduplicate_accounts(
        num_accounts: usize,
        instruction_accounts: &mut [InstructionAccount],
    ) -> Vec<u8> {
        let mut dedup_map = vec![u8::MAX; num_accounts];
        for idx_in_ix in 0..instruction_accounts.len() {
            let first_occurrence_in_ix = dedup_map
                .get_mut(
                    instruction_accounts
                        .get(idx_in_ix)
                        .unwrap()
                        .index_in_transaction as usize,
                )
                .unwrap();
            if *first_occurrence_in_ix == u8::MAX {
                *first_occurrence_in_ix = idx_in_ix as u8;
            } else {
                // Let's update the signer and writable flags for the first appearance of this
                // account.
                let [this_account, other_account] = instruction_accounts
                    .get_disjoint_mut([idx_in_ix, *first_occurrence_in_ix as usize])
                    .expect("Accounts indices must exist in array");

                other_account.set_is_signer(other_account.is_signer() || this_account.is_signer());
                other_account
                    .set_is_writable(other_account.is_writable() || this_account.is_writable());
            }
        }

        Self::replicate_account_flags(instruction_accounts, &dedup_map);
        dedup_map
    }

    /// Replicate account flags to duplicated accounts.
    /// This function only works if the accounts had been previously deduplicated, like in
    /// `deduplicate_accounts` and `build_instruction_frame`.
    pub fn replicate_account_flags(
        instruction_accounts: &mut [InstructionAccount],
        dedup_map: &[u8],
    ) {
        for current_index in 0..instruction_accounts.len() {
            let instruction_account = instruction_accounts.get(current_index).unwrap();
            let other_account_index = *dedup_map
                .get(instruction_account.index_in_transaction as usize)
                .expect("Deduplication map must contain this account")
                as usize;

            let Ok([current_account, reference_account]) =
                instruction_accounts.get_disjoint_mut([current_index, other_account_index])
            else {
                continue;
            };

            // The deduplication procedure must have used the first occurrence of the account
            // as the source of truths for the flags.
            current_account
                .set_is_signer(current_account.is_signer() || reference_account.is_signer());
            current_account
                .set_is_writable(current_account.is_writable() || reference_account.is_writable());
        }
    }

    /// A version of `configure_top_level_instruction` to help creating the deduplication map in tests
    pub fn configure_top_level_instruction_for_tests(
        &mut self,
        program_index: IndexOfAccount,
        mut instruction_accounts: Vec<InstructionAccount>,
        instruction_data: Vec<u8>,
    ) -> Result<(), InstructionError> {
        debug_assert!(instruction_accounts.len() <= u8::MAX as usize);
        let dedup_map = Self::deduplicate_accounts(
            self.get_number_of_accounts() as usize,
            &mut instruction_accounts,
        );

        self.configure_instruction_at_index(
            self.next_top_level_instruction_index,
            program_index,
            instruction_accounts,
            dedup_map,
            Cow::Owned(instruction_data),
            None,
        )?;
        Ok(())
    }

    /// A helper function to facilitate creating a CPI in tests
    pub fn configure_next_cpi_for_tests(
        &mut self,
        program_index: IndexOfAccount,
        mut instruction_accounts: Vec<InstructionAccount>,
        instruction_data: Vec<u8>,
    ) -> Result<(), InstructionError> {
        debug_assert!(instruction_accounts.len() <= u8::MAX as usize);
        let dedup_map = Self::deduplicate_accounts(
            self.get_number_of_accounts() as usize,
            &mut instruction_accounts,
        );
        let caller_index = self.get_current_instruction_index()?;
        let cpi_index = self.get_instruction_trace_length();
        self.configure_instruction_at_index(
            cpi_index,
            program_index,
            instruction_accounts,
            dedup_map,
            Cow::Owned(instruction_data),
            Some(caller_index as u16),
        )?;
        Ok(())
    }

    /// Pushes the next instruction
    pub fn push(&mut self, detect_overflow_early: bool) -> Result<(), InstructionError> {
        let nesting_level = self.get_instruction_stack_height();
        if !self.instruction_stack.is_empty() && self.lamports_delta.get() != 0 {
            return Err(InstructionError::UnbalancedInstruction);
        }
        {
            let instruction = self
                .instruction_trace
                .last_mut()
                .ok_or(InstructionError::CallDepth)?;
            instruction.nesting_level = nesting_level as u16;
        }

        if !detect_overflow_early
            && self.number_of_called_instructions_in_trace() >= self.instruction_trace_capacity
        {
            return Err(InstructionError::MaxInstructionTraceLengthExceeded);
        }

        if detect_overflow_early
            && ((self.transaction_frame.total_number_of_instructions_in_trace as usize
                > self.instruction_trace_capacity)
                || (self.number_of_called_instructions_in_trace()
                    >= self.instruction_trace_capacity))
        {
            // The condition after the OR is necessary if in any case we execute more top
            // level instructions than expected, since `total_number_of_instructions_in_trace` is
            // with the number of top level instructions when TransactionContext is created
            // and only updated for CPIs afterward.
            //
            // Having more top-level instructions than TransactionContext was created with
            // should be impossible to happen with the current code configuration, so the extra
            // check serves as a failsafe guard.
            return Err(InstructionError::MaxInstructionTraceLengthExceeded);
        }

        let (index_in_trace, current_top_level_instruction) = if self.instruction_stack.is_empty() {
            let index = self.next_top_level_instruction_index;
            self.next_top_level_instruction_index =
                self.next_top_level_instruction_index.saturating_add(1);
            (index, index)
        } else {
            let index = self.get_instruction_trace_length();
            self.transaction_frame.number_of_cpis_in_trace = self
                .transaction_frame
                .number_of_cpis_in_trace
                .saturating_add(1);
            self.instruction_trace.push(InstructionFrame::default());
            (
                index,
                self.next_top_level_instruction_index.saturating_sub(1),
            )
        };

        if nesting_level >= self.instruction_stack_capacity {
            return Err(InstructionError::CallDepth);
        }
        self.transaction_frame.current_executing_instruction = index_in_trace as u16;
        self.instruction_stack.push(index_in_trace);
        if let Some(index_in_transaction) = self.find_index_of_account(&instructions::id()) {
            let mut mut_account_ref = self.accounts.try_borrow_mut(index_in_transaction)?;
            if mut_account_ref.owner() != &solana_sdk_ids::sysvar::id() {
                return Err(InstructionError::InvalidAccountOwner);
            }
            instructions::store_current_index_checked(
                mut_account_ref.data_as_mut_slice(),
                current_top_level_instruction as u16,
            )?;
        }
        Ok(())
    }

    /// Pops the current instruction
    pub fn pop(&mut self) -> Result<(), InstructionError> {
        if self.instruction_stack.is_empty() {
            return Err(InstructionError::CallDepth);
        }
        // Verify (before we pop) that the total sum of all lamports in this instruction did not change
        let detected_an_unbalanced_instruction =
            self.get_current_instruction_context()
                .and_then(|instruction_context| {
                    // Verify all executable accounts have no outstanding refs
                    self.accounts
                        .try_borrow_mut(
                            instruction_context.get_index_of_program_account_in_transaction()?,
                        )
                        .map_err(|err| {
                            if err == InstructionError::AccountBorrowFailed {
                                InstructionError::AccountBorrowOutstanding
                            } else {
                                err
                            }
                        })?;
                    Ok(self.lamports_delta.get() != 0)
                });
        // Always pop, even if we `detected_an_unbalanced_instruction`
        self.instruction_stack.pop();
        if let Some(instr_idx) = self.instruction_stack.last() {
            self.transaction_frame.current_executing_instruction = *instr_idx as u16;
        }
        if detected_an_unbalanced_instruction? {
            Err(InstructionError::UnbalancedInstruction)
        } else {
            Ok(())
        }
    }

    /// Gets the return data of the current instruction or any above
    pub fn get_return_data(&self) -> (&Pubkey, &[u8]) {
        (
            &self.transaction_frame.return_data_pubkey,
            &self.return_data_bytes,
        )
    }

    /// Set the return data of the current instruction
    pub fn set_return_data(
        &mut self,
        program_id: Pubkey,
        data: Vec<u8>,
    ) -> Result<(), InstructionError> {
        self.transaction_frame.return_data_pubkey = program_id;
        self.transaction_frame
            .return_data_scratchpad
            .set_len(data.len() as u64);
        self.return_data_bytes = data;
        Ok(())
    }

    /// Returns a new account data write access handler
    pub fn access_violation_handler(
        &self,
        virtual_address_space_adjustments: bool,
        account_data_direct_mapping: bool,
    ) -> AccessViolationHandler {
        let accounts = Rc::clone(&self.accounts);
        Box::new(
            move |_context_object: &mut dyn ContextObject,
                  region: &mut MemoryRegion,
                  address_space_reserved_for_region: u64,
                  access_type: AccessType,
                  vm_addr: u64,
                  len: u64| {
                let region_vm_addr_start = region.vm_addr_range().start;
                let vm_end_addr = vm_addr.saturating_add(len);
                let requested_length = vm_end_addr.saturating_sub(region_vm_addr_start) as usize;
                if requested_length > address_space_reserved_for_region as usize {
                    // Requested access goes further than the region could possibly grow.
                    return;
                }
                let Some(index_in_transaction) = region.access_violation_handler_payload else {
                    // This region is not a writable account.
                    let max_stack_size = 0x40000;
                    debug_assert_eq!(
                        max_stack_size,
                        solana_sbpf::vm::get_stack_frame_size().saturating_mul(MAX_CALL_DEPTH)
                    );
                    if region_vm_addr_start == MM_STACK_START && requested_length <= max_stack_size
                    {
                        let data_ptr = region.host_buffer().ptr() as *mut u8;
                        let new_buffer = std::ptr::slice_from_raw_parts_mut(
                            data_ptr,
                            region.len().max(requested_length),
                        );
                        unsafe {
                            region.redirect(new_buffer);
                        }
                    }
                    return;
                };
                if access_type == AccessType::Load {
                    return;
                }

                // The four calls below can't really fail. If they fail because of a bug,
                // whatever is writing will trigger an EbpfError::AccessViolation like
                // if the region was readonly, and the transaction will fail gracefully.
                let Ok(mut account) = accounts.try_borrow_mut(index_in_transaction) else {
                    debug_assert!(false);
                    return;
                };

                let remaining_allowed_growth = MAX_ACCOUNT_DATA_GROWTH_PER_TRANSACTION
                    .saturating_sub(accounts.resize_delta())
                    .max(0) as usize;

                let new_len = if requested_length > region.len() {
                    // Realloc immediately here to fit the requested access,
                    // then later in CPI or deserialization realloc again to the
                    // account length the program stored in AccountInfo.
                    let old_len = account.data().len();
                    let new_len = (address_space_reserved_for_region as usize)
                        .min(MAX_ACCOUNT_DATA_LEN as usize)
                        .min(old_len.saturating_add(remaining_allowed_growth));
                    // The last two min operations ensure the following:
                    debug_assert!(accounts.can_data_be_resized(old_len, new_len).is_ok());
                    if requested_length > new_len
                        || accounts
                            .update_accounts_resize_delta(old_len, new_len)
                            .is_err()
                    {
                        return;
                    }
                    Some(new_len)
                } else {
                    None
                };

                if accounts.touch(index_in_transaction).is_err() {
                    debug_assert!(false);
                    return;
                }

                if let Some(new_len) = new_len {
                    account.resize(new_len, 0);
                    let data_ptr = region.host_buffer().ptr() as *mut u8;
                    let new_buffer = std::ptr::slice_from_raw_parts_mut(data_ptr, new_len);
                    unsafe {
                        // SAFETY:
                        //
                        // Contract from `MemoryRegion::redirect`: MemoryRegion must point to a
                        // valid object live for the duration of this `MemoryMapping`.
                        //
                        // Evidence: There are two distinct cases, when the account buffer is
                        // serialized and when the account buffer is directly mapped.
                        // * In the serialization case we continue pointing at the same buffer as
                        // before, and the original buffer must have satisfied the liveness
                        // condition before.
                        // * In the direct mapping case `account.resize` invalidates the buffer this
                        // region has been pointing at, but this is fixed up later in the "unshare"
                        // branch later.
                        // * In the serialization case the section of serialized buffer has the
                        // necessary padding after the account payload proper for resize. This
                        // padding is a part of the originally constructed `MemoryRegion` and is
                        // only later subsliced to not expose it before the first access to the
                        // area (which invokes this handler.)
                        //
                        // Contract from `MemoryRegion::redirect`: For `MemoryRegion`s marked
                        // writable, the host buffer must accept arbitrary bytes being overwritten
                        // without it resulting in unsoundness.
                        //
                        // Evidence: The account payloads dont have any internal soundness
                        // invariants. The buffer in the serialization case starts off and remains
                        // writable (even though the HostBuffer might have been initially created as
                        // immutable.) In the direct mapping case we redirect the region to the
                        // buffer stored in the account later on.
                        region.redirect(new_buffer);
                    }
                }

                // Potentially unshare / make the account shared data unique (CoW logic).
                if virtual_address_space_adjustments && account_data_direct_mapping {
                    unsafe {
                        // SAFETY: refer to the comment above.
                        region.redirect(account.raw_mut_data_slice());
                    }
                }
            },
        )
    }

    /// Take ownership of the instruction trace
    pub fn take_instruction_trace(&mut self) -> InstructionTrace<'_> {
        // The last frame is a placeholder for the next instruction to be executed, so it
        // is empty.
        self.instruction_trace.pop();
        (
            std::mem::take(&mut self.instruction_trace),
            std::mem::take(&mut self.instruction_accounts),
            std::mem::take(&mut self.instruction_data),
        )
    }

    /// Called instruction are those that the program runtime has already called into. It
    /// encompasses instructions under execution (e.g. all nested CPIs are already called) and
    /// finished ones.
    ///
    /// Top level instructions that have not yet been executed aren't considered called.
    pub fn number_of_called_instructions_in_trace(&self) -> usize {
        self.next_top_level_instruction_index
            .saturating_add(self.transaction_frame.number_of_cpis_in_trace as usize)
    }

    /// Return next top level instruction to execute
    pub fn next_top_level_instruction_index(&self) -> usize {
        self.next_top_level_instruction_index
    }

    /// Return number of CPIs in instruction trace
    pub fn number_of_cpis_in_trace(&self) -> usize {
        self.transaction_frame.number_of_cpis_in_trace as usize
    }
}

/// Return data at the end of a transaction
#[cfg(not(any(target_arch = "bpf", target_arch = "sbf")))]
#[cfg_attr(feature = "serde", derive(serde::Deserialize, serde::Serialize))]
#[cfg_attr(feature = "wincode", derive(wincode::SchemaRead, wincode::SchemaWrite))]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TransactionReturnData {
    pub program_id: Pubkey,
    pub data: Vec<u8>,
}

/// Everything that needs to be recorded from a TransactionContext after execution
#[cfg(not(any(target_arch = "bpf", target_arch = "sbf")))]
pub struct ExecutionRecord {
    pub accounts: Vec<KeyedAccountSharedData>,
    pub return_data: TransactionReturnData,
    /// Parallel to `accounts`: whether each account was modified by the VM.
    pub touched_flags: Box<[bool]>,
    pub accounts_resize_delta: i64,
}

/// Used by the bank in the runtime to write back the processed accounts and recorded instructions
#[cfg(not(any(target_arch = "bpf", target_arch = "sbf")))]
impl From<TransactionContext<'_>> for ExecutionRecord {
    fn from(context: TransactionContext) -> Self {
        let (accounts, touched_flags, resize_delta) = Rc::try_unwrap(context.accounts)
            .expect("transaction_context.accounts has unexpected outstanding refs")
            .take();

        // The flags only needed interior mutability while the VM was running.
        // Now that we own them, unwrap the per-element `Cell`s into a plain
        // `Box<[bool]>`. `Vec::from` reuses the box's allocation and the mapped
        // collect reuses that same buffer in place (`Cell<bool>` and `bool` have
        // identical layout), so no reallocation occurs.
        let touched_flags: Box<[bool]> = Vec::from(touched_flags)
            .into_iter()
            .map(|flag| flag.into_inner())
            .collect();

        let return_data = TransactionReturnData {
            program_id: context.transaction_frame.return_data_pubkey,
            data: context.return_data_bytes,
        };

        Self {
            accounts,
            return_data,
            touched_flags,
            accounts_resize_delta: Cell::into_inner(resize_delta),
        }
    }
}

#[cfg(all(test, not(target_arch = "sbf"), not(target_arch = "bpf")))]
mod tests {
    use {super::*, crate::MAX_INSTRUCTION_TRACE_LENGTH, test_case::test_case};

    #[test]
    fn test_instructions_sysvar_store_index_checked() {
        let build_transaction_context = |account: AccountSharedData| {
            TransactionContext::new(
                vec![
                    (Pubkey::new_unique(), AccountSharedData::default()),
                    (instructions::id(), account),
                ],
                Rent::default(),
                /* max_instruction_stack_depth */ 2,
                /* max_instruction_trace_length */ 2,
                /* number_of_top_level_instructions */ 1,
            )
        };

        let correct_space = 2;
        let rent_exempt_lamports = Rent::default().minimum_balance(correct_space);

        // First try it with the wrong owner.
        let account = AccountSharedData::new_with_data(
            rent_exempt_lamports,
            vec![0; correct_space],
            &Pubkey::new_unique(),
        );
        assert_eq!(
            build_transaction_context(account).push(true),
            Err(InstructionError::InvalidAccountOwner),
        );

        // Now with the wrong data length.
        let account = AccountSharedData::empty(rent_exempt_lamports, &solana_sdk_ids::sysvar::id());
        assert_eq!(
            build_transaction_context(account).push(true),
            Err(InstructionError::AccountDataTooSmall),
        );

        // Finally provide the correct account setup.
        let account = AccountSharedData::new_with_data(
            rent_exempt_lamports,
            vec![0; correct_space],
            &solana_sdk_ids::sysvar::id(),
        );
        assert_eq!(build_transaction_context(account).push(true), Ok(()),);
    }

    #[test]
    fn test_invalid_native_loader_index() {
        let mut transaction_context = TransactionContext::new(
            vec![(
                Pubkey::new_unique(),
                AccountSharedData::new_with_data(1, vec![0; 1], &Pubkey::new_unique()),
            )],
            Rent::default(),
            20,
            20,
            1,
        );

        transaction_context
            .configure_top_level_instruction_for_tests(
                u16::MAX,
                vec![InstructionAccount::new(0, false, false)],
                vec![],
            )
            .unwrap();
        let instruction_context = transaction_context.get_next_instruction_context().unwrap();

        let result = instruction_context.get_index_of_program_account_in_transaction();
        assert_eq!(result, Err(InstructionError::MissingAccount));

        let result = instruction_context.get_program_key();
        assert_eq!(result, Err(InstructionError::MissingAccount));

        let result = instruction_context.get_program_owner();
        assert_eq!(result.err(), Some(InstructionError::MissingAccount));
    }

    #[test]
    fn test_instruction_shared_items() {
        let transaction_accounts = vec![(Pubkey::new_unique(), AccountSharedData::default()); 11];
        let mut transaction_context =
            TransactionContext::new(transaction_accounts, Rent::default(), 20, 20, 3);

        let instruction_accounts_1 = vec![
            InstructionAccount::new(0, false, true),
            InstructionAccount::new(3, true, false),
        ];
        transaction_context
            .configure_top_level_instruction_for_tests(
                1,
                instruction_accounts_1.clone(),
                vec![1, 2, 3, 4],
            )
            .unwrap();
        transaction_context.push(true).unwrap();

        let instruction_accounts_2 = vec![
            InstructionAccount::new(0, false, true),
            InstructionAccount::new(3, true, false),
            InstructionAccount::new(5, false, false),
        ];
        transaction_context
            .configure_top_level_instruction_for_tests(
                1,
                instruction_accounts_2.clone(),
                vec![5, 6, 7, 8, 9],
            )
            .unwrap();
        transaction_context.push(true).unwrap();

        let instruction_accounts_3 = vec![
            InstructionAccount::new(0, false, true),
            InstructionAccount::new(3, true, false),
            InstructionAccount::new(5, false, false),
            InstructionAccount::new(3, false, false),
            InstructionAccount::new(10, false, false),
        ];
        transaction_context
            .configure_top_level_instruction_for_tests(
                1,
                instruction_accounts_3.clone(),
                vec![10, 11],
            )
            .unwrap();
        transaction_context.push(true).unwrap();

        let first_ix_context = transaction_context
            .get_instruction_context_at_index_in_trace(0)
            .unwrap();
        assert_eq!(
            instruction_accounts_1.as_slice(),
            first_ix_context.instruction_accounts
        );
        assert_eq!(
            *first_ix_context.instruction_data,
            **transaction_context.instruction_data.first().unwrap()
        );
        for (idx_in_ix, acc) in instruction_accounts_1.iter().enumerate() {
            assert_eq!(
                *first_ix_context
                    .dedup_map
                    .get(acc.index_in_transaction as usize)
                    .unwrap(),
                idx_in_ix as u8
            );
        }

        let second_ix_context = transaction_context
            .get_instruction_context_at_index_in_trace(1)
            .unwrap();
        assert_eq!(
            instruction_accounts_2.as_slice(),
            second_ix_context.instruction_accounts
        );
        assert_eq!(
            *second_ix_context.instruction_data,
            **transaction_context.instruction_data.get(1).unwrap()
        );
        for (idx_in_ix, acc) in instruction_accounts_2.iter().enumerate() {
            assert_eq!(
                *second_ix_context
                    .dedup_map
                    .get(acc.index_in_transaction as usize)
                    .unwrap(),
                idx_in_ix as u8
            );
        }

        let third_ix_context = transaction_context
            .get_instruction_context_at_index_in_trace(2)
            .unwrap();
        assert_eq!(
            vec![
                InstructionAccount::new(0, false, true),
                InstructionAccount::new(3, true, false),
                InstructionAccount::new(5, false, false),
                InstructionAccount::new(3, true, false),
                InstructionAccount::new(10, false, false),
            ]
            .as_slice(),
            third_ix_context.instruction_accounts
        );

        assert_eq!(
            *third_ix_context.instruction_data,
            **transaction_context.instruction_data.get(2).unwrap()
        );
        for (idx_in_ix, acc) in instruction_accounts_3.iter().enumerate() {
            if idx_in_ix == 3 {
                assert_eq!(
                    *third_ix_context
                        .dedup_map
                        .get(acc.index_in_transaction as usize)
                        .unwrap(),
                    1
                );
            } else {
                assert_eq!(
                    *third_ix_context
                        .dedup_map
                        .get(acc.index_in_transaction as usize)
                        .unwrap(),
                    idx_in_ix as u8
                );
            }
        }
    }

    #[test]
    fn test_number_of_instructions() {
        let transaction_accounts = vec![(Pubkey::new_unique(), AccountSharedData::default()); 3];
        let mut transaction_context =
            TransactionContext::new(transaction_accounts, Rent::default(), 20, 20, 2);
        assert_eq!(
            transaction_context
                .transaction_frame
                .number_of_cpis_in_trace,
            0
        );

        // Instruction #0
        transaction_context
            .configure_instruction_at_index(
                0,
                0,
                vec![InstructionAccount::new(1, false, false)],
                vec![0; 3],
                Vec::new().into(),
                None,
            )
            .unwrap();

        // Instruction #1
        transaction_context
            .configure_instruction_at_index(
                1,
                0,
                vec![InstructionAccount::new(1, false, false)],
                vec![0; 3],
                Vec::new().into(),
                None,
            )
            .unwrap();

        // Executing instruction #0
        transaction_context.push(true).unwrap();
        assert_eq!(
            transaction_context
                .transaction_frame
                .current_executing_instruction,
            0
        );
        assert_eq!(
            transaction_context.number_of_called_instructions_in_trace(),
            1
        );

        assert_eq!(
            transaction_context
                .transaction_frame
                .total_number_of_instructions_in_trace,
            2
        );

        assert_eq!(
            transaction_context
                .transaction_frame
                .number_of_cpis_in_trace,
            0
        );

        assert_eq!(
            transaction_context
                .transaction_frame
                .cpi_data_scratchpad
                .ptr(),
            GUEST_INSTRUCTION_DATA_BASE_ADDRESS.saturating_add(GUEST_REGION_SIZE.saturating_mul(2))
        );
        assert_eq!(
            transaction_context
                .transaction_frame
                .cpi_data_scratchpad
                .len(),
            0,
        );
        assert_eq!(
            transaction_context
                .transaction_frame
                .cpi_accounts_scratchpad
                .ptr(),
            GUEST_INSTRUCTION_ACCOUNT_BASE_ADDRESS
                .saturating_add(GUEST_REGION_SIZE.saturating_mul(2))
        );
        assert_eq!(
            transaction_context
                .transaction_frame
                .cpi_data_scratchpad
                .len(),
            0,
        );

        assert_eq!(
            transaction_context.number_of_called_instructions_in_trace(),
            1
        );

        // Instruction #0 does a CPI.
        transaction_context
            .configure_next_cpi_for_tests(
                0,
                vec![InstructionAccount::new(2, false, true)],
                Vec::new(),
            )
            .unwrap();

        transaction_context.push(true).unwrap();
        assert_eq!(
            transaction_context
                .transaction_frame
                .current_executing_instruction,
            2
        );

        assert_eq!(
            transaction_context
                .transaction_frame
                .total_number_of_instructions_in_trace,
            3
        );
        assert_eq!(
            transaction_context
                .transaction_frame
                .number_of_cpis_in_trace,
            1
        );
        assert_eq!(
            transaction_context.number_of_called_instructions_in_trace(),
            2
        );

        assert_eq!(
            transaction_context
                .transaction_frame
                .cpi_data_scratchpad
                .ptr(),
            GUEST_INSTRUCTION_DATA_BASE_ADDRESS.saturating_add(GUEST_REGION_SIZE.saturating_mul(3))
        );
        assert_eq!(
            transaction_context
                .transaction_frame
                .cpi_accounts_scratchpad
                .ptr(),
            GUEST_INSTRUCTION_ACCOUNT_BASE_ADDRESS
                .saturating_add(GUEST_REGION_SIZE.saturating_mul(3))
        );

        // A nested CPI
        transaction_context
            .configure_next_cpi_for_tests(
                0,
                vec![InstructionAccount::new(2, false, true)],
                Vec::new(),
            )
            .unwrap();

        transaction_context.push(true).unwrap();
        assert_eq!(
            transaction_context
                .transaction_frame
                .current_executing_instruction,
            3
        );

        assert_eq!(
            transaction_context
                .transaction_frame
                .total_number_of_instructions_in_trace,
            4
        );

        assert_eq!(
            transaction_context
                .transaction_frame
                .cpi_data_scratchpad
                .ptr(),
            GUEST_INSTRUCTION_DATA_BASE_ADDRESS.saturating_add(GUEST_REGION_SIZE.saturating_mul(4))
        );
        assert_eq!(
            transaction_context
                .transaction_frame
                .cpi_accounts_scratchpad
                .ptr(),
            GUEST_INSTRUCTION_ACCOUNT_BASE_ADDRESS
                .saturating_add(GUEST_REGION_SIZE.saturating_mul(4))
        );

        assert_eq!(
            transaction_context
                .transaction_frame
                .number_of_cpis_in_trace,
            2
        );

        assert_eq!(
            transaction_context.number_of_called_instructions_in_trace(),
            3
        );
        // Return from nested CPI
        transaction_context.pop().unwrap();
        assert_eq!(
            transaction_context.number_of_called_instructions_in_trace(),
            3
        );

        assert_eq!(
            transaction_context
                .transaction_frame
                .total_number_of_instructions_in_trace,
            4
        );
        assert_eq!(
            transaction_context
                .transaction_frame
                .number_of_cpis_in_trace,
            2,
        );
        assert_eq!(
            transaction_context
                .transaction_frame
                .current_executing_instruction,
            2
        );

        // A second nested CPI
        transaction_context
            .configure_next_cpi_for_tests(
                0,
                vec![InstructionAccount::new(2, false, true)],
                Vec::new(),
            )
            .unwrap();

        transaction_context.push(true).unwrap();
        assert_eq!(
            transaction_context
                .transaction_frame
                .current_executing_instruction,
            4
        );

        assert_eq!(
            transaction_context
                .transaction_frame
                .total_number_of_instructions_in_trace,
            5
        );

        assert_eq!(
            transaction_context
                .transaction_frame
                .cpi_data_scratchpad
                .ptr(),
            GUEST_INSTRUCTION_DATA_BASE_ADDRESS.saturating_add(GUEST_REGION_SIZE.saturating_mul(5))
        );
        assert_eq!(
            transaction_context
                .transaction_frame
                .cpi_accounts_scratchpad
                .ptr(),
            GUEST_INSTRUCTION_ACCOUNT_BASE_ADDRESS
                .saturating_add(GUEST_REGION_SIZE.saturating_mul(5))
        );

        assert_eq!(
            transaction_context
                .transaction_frame
                .number_of_cpis_in_trace,
            3
        );
        assert_eq!(
            transaction_context.number_of_called_instructions_in_trace(),
            4
        );

        // Return from second nested CPI
        transaction_context.pop().unwrap();

        assert_eq!(
            transaction_context
                .transaction_frame
                .current_executing_instruction,
            2
        );

        assert_eq!(
            transaction_context
                .transaction_frame
                .total_number_of_instructions_in_trace,
            5
        );

        assert_eq!(
            transaction_context
                .transaction_frame
                .cpi_data_scratchpad
                .ptr(),
            GUEST_INSTRUCTION_DATA_BASE_ADDRESS.saturating_add(GUEST_REGION_SIZE.saturating_mul(5))
        );
        assert_eq!(
            transaction_context
                .transaction_frame
                .cpi_accounts_scratchpad
                .ptr(),
            GUEST_INSTRUCTION_ACCOUNT_BASE_ADDRESS
                .saturating_add(GUEST_REGION_SIZE.saturating_mul(5))
        );

        assert_eq!(
            transaction_context
                .transaction_frame
                .number_of_cpis_in_trace,
            3
        );

        // Return from first CPI
        transaction_context.pop().unwrap();
        assert_eq!(
            transaction_context.number_of_called_instructions_in_trace(),
            4
        );

        assert_eq!(
            transaction_context
                .transaction_frame
                .current_executing_instruction,
            0
        );

        assert_eq!(
            transaction_context
                .transaction_frame
                .total_number_of_instructions_in_trace,
            5
        );

        assert_eq!(
            transaction_context
                .transaction_frame
                .cpi_data_scratchpad
                .ptr(),
            GUEST_INSTRUCTION_DATA_BASE_ADDRESS.saturating_add(GUEST_REGION_SIZE.saturating_mul(5))
        );
        assert_eq!(
            transaction_context
                .transaction_frame
                .cpi_accounts_scratchpad
                .ptr(),
            GUEST_INSTRUCTION_ACCOUNT_BASE_ADDRESS
                .saturating_add(GUEST_REGION_SIZE.saturating_mul(5))
        );

        assert_eq!(
            transaction_context
                .transaction_frame
                .number_of_cpis_in_trace,
            3,
        );

        // Let's go to Instruction #1 (top level)
        transaction_context.pop().unwrap();
        transaction_context.push(true).unwrap();
        assert_eq!(
            transaction_context
                .transaction_frame
                .current_executing_instruction,
            1,
        );
        assert_eq!(
            transaction_context
                .transaction_frame
                .number_of_cpis_in_trace,
            3
        );

        // Instruction #1 will do a CPI.
        transaction_context
            .configure_next_cpi_for_tests(
                0,
                vec![InstructionAccount::new(2, false, true)],
                Vec::new(),
            )
            .unwrap();

        transaction_context.push(true).unwrap();

        assert_eq!(
            transaction_context
                .transaction_frame
                .current_executing_instruction,
            5,
        );

        assert_eq!(
            transaction_context
                .transaction_frame
                .total_number_of_instructions_in_trace,
            6
        );

        assert_eq!(
            transaction_context
                .transaction_frame
                .cpi_data_scratchpad
                .ptr(),
            GUEST_INSTRUCTION_DATA_BASE_ADDRESS.saturating_add(GUEST_REGION_SIZE.saturating_mul(6))
        );
        assert_eq!(
            transaction_context
                .transaction_frame
                .cpi_accounts_scratchpad
                .ptr(),
            GUEST_INSTRUCTION_ACCOUNT_BASE_ADDRESS
                .saturating_add(GUEST_REGION_SIZE.saturating_mul(6))
        );

        assert_eq!(
            transaction_context
                .transaction_frame
                .number_of_cpis_in_trace,
            4
        );
        assert_eq!(
            transaction_context.number_of_called_instructions_in_trace(),
            6
        );

        // Return from CPI
        transaction_context.pop().unwrap();
        assert_eq!(
            transaction_context
                .transaction_frame
                .number_of_cpis_in_trace,
            4
        );
        assert_eq!(
            transaction_context
                .transaction_frame
                .current_executing_instruction,
            1,
        );

        transaction_context.pop().unwrap();
    }

    #[test]
    fn test_get_current_instruction_index() {
        let transaction_accounts = vec![(Pubkey::new_unique(), AccountSharedData::default()); 3];
        let mut transaction_context =
            TransactionContext::new(transaction_accounts, Rent::default(), 20, 20, 2);

        // First top level instruction
        transaction_context
            .configure_instruction_at_index(
                0,
                1,
                vec![
                    InstructionAccount::new(0, false, false),
                    InstructionAccount::new(1, false, false),
                ],
                vec![u8::MAX; 3],
                Cow::Owned(Vec::new()),
                None,
            )
            .unwrap();

        // Second top-level instruction
        transaction_context
            .configure_instruction_at_index(
                1,
                1,
                vec![
                    InstructionAccount::new(0, false, false),
                    InstructionAccount::new(1, false, true),
                ],
                vec![u8::MAX; 3],
                Cow::Owned(Vec::new()),
                None,
            )
            .unwrap();

        transaction_context.push(true).unwrap();
        assert_eq!(
            transaction_context.get_current_instruction_index().unwrap(),
            0
        );

        transaction_context.pop().unwrap();

        transaction_context.push(true).unwrap();
        assert_eq!(
            transaction_context.get_current_instruction_index().unwrap(),
            1
        );

        // Simulating a CPI
        transaction_context
            .configure_next_cpi_for_tests(
                1,
                vec![
                    InstructionAccount::new(0, false, true),
                    InstructionAccount::new(1, false, false),
                ],
                Vec::new(),
            )
            .unwrap();
        transaction_context.push(true).unwrap();
        assert_eq!(
            transaction_context.get_current_instruction_index().unwrap(),
            2
        );

        // Yet another CPI
        transaction_context
            .configure_next_cpi_for_tests(
                1,
                vec![
                    InstructionAccount::new(0, false, true),
                    InstructionAccount::new(1, false, false),
                ],
                Vec::new(),
            )
            .unwrap();
        transaction_context.push(true).unwrap();
        assert_eq!(
            transaction_context.get_current_instruction_index().unwrap(),
            3
        );

        // CPI return
        transaction_context.pop().unwrap();
        assert_eq!(
            transaction_context.get_current_instruction_index().unwrap(),
            2
        );

        // CPI return 2
        transaction_context.pop().unwrap();
        assert_eq!(
            transaction_context.get_current_instruction_index().unwrap(),
            1
        );
    }

    #[test]
    fn test_deduplicate_accounts() {
        let mut instruction_accounts = vec![
            InstructionAccount::new(0, false, true), // Account 0, writable
            InstructionAccount::new(1, true, false), // Account 1, signer
            InstructionAccount::new(0, false, false), // Account 0 again, not writable
            InstructionAccount::new(2, false, true), // Account 2, writable
            InstructionAccount::new(1, true, false), // Account 1 again, signer
        ];

        let dedup_map = TransactionContext::deduplicate_accounts(
            instruction_accounts.len(),
            &mut instruction_accounts,
        );

        // Check that the dedup_map correctly maps duplicate accounts
        assert_eq!(
            *dedup_map.first().unwrap(),
            0,
            "account must be a duplicate of itself"
        );
        assert_eq!(
            *dedup_map.get(1).unwrap(),
            1,
            "account must be a duplicate of itself"
        );
        assert_eq!(
            *dedup_map.get(2).unwrap(),
            3,
            "account must be a duplicate of itself"
        );

        // Check that duplicate accounts are properly merged
        let acc = instruction_accounts.first().unwrap();
        assert_eq!(acc.index_in_transaction, 0);
        assert!(
            !acc.is_signer(),
            "Must not be a signer because account 1 is not signer"
        );
        assert!(
            acc.is_writable(),
            "Must be writable because account 0 is writable"
        );

        let acc = instruction_accounts.get(1).unwrap();
        assert_eq!(acc.index_in_transaction, 1);
        assert!(
            acc.is_signer(),
            "Must be signer because account 1 is signer"
        );
        assert!(
            !acc.is_writable(),
            "Must not be writable because account 1 is not writable"
        );

        let acc = instruction_accounts.get(2).unwrap();
        assert_eq!(acc.index_in_transaction, 0);
        assert!(!acc.is_signer(), "Should be merged from account 1");
        assert!(acc.is_writable(), "Should be merged from account 0");

        let acc = instruction_accounts.get(3).unwrap();
        assert_eq!(acc.index_in_transaction, 2);
        assert!(!acc.is_signer());
        assert!(acc.is_writable());

        let acc = instruction_accounts.get(4).unwrap();
        assert_eq!(acc.index_in_transaction, 1);
        assert!(
            acc.is_signer(),
            "Must be signer because account 1 is signer"
        );
        assert!(
            !acc.is_writable(),
            "Must not be writable because account 1 is not writable"
        );

        // Verify that the deduplication map correctly identifies duplicates
        assert_eq!(
            *dedup_map.first().unwrap(),
            0,
            "account must be a duplicate of itself"
        );
        assert_eq!(
            *dedup_map.get(1).unwrap(),
            1,
            "account must be a duplicate of itself"
        );
        assert_eq!(
            *dedup_map.get(2).unwrap(),
            3,
            "account must be a duplicate of itself"
        );
    }

    #[test]
    fn test_deduplicate_accounts_no_duplicates() {
        let mut instruction_accounts = vec![
            InstructionAccount::new(0, false, true),
            InstructionAccount::new(1, true, false),
            InstructionAccount::new(2, false, false),
        ];

        let dedup_map = TransactionContext::deduplicate_accounts(
            instruction_accounts.len(),
            &mut instruction_accounts,
        );

        // Check that the dedup_map correctly maps each account to itself
        assert_eq!(
            *dedup_map.first().unwrap(),
            0,
            "account must be a duplicate of itself"
        );
        assert_eq!(
            *dedup_map.get(1).unwrap(),
            1,
            "account must be a duplicate of itself"
        );
        assert_eq!(
            *dedup_map.get(2).unwrap(),
            2,
            "account must be a duplicate of itself"
        );

        // Check that accounts are not modified
        let acc = instruction_accounts.first().unwrap();
        assert_eq!(acc.index_in_transaction, 0);
        assert!(!acc.is_signer());
        assert!(acc.is_writable());

        let acc = instruction_accounts.get(1).unwrap();
        assert_eq!(acc.index_in_transaction, 1);
        assert!(acc.is_signer());
        assert!(!acc.is_writable());

        let acc = instruction_accounts.get(2).unwrap();
        assert_eq!(acc.index_in_transaction, 2);
        assert!(!acc.is_signer());
        assert!(!acc.is_writable());
    }

    #[test]
    fn test_deduplicate_accounts_all_duplicates() {
        let mut instruction_accounts = vec![
            InstructionAccount::new(0, false, true),
            InstructionAccount::new(0, true, false),
            InstructionAccount::new(0, false, false),
        ];

        let dedup_map = TransactionContext::deduplicate_accounts(
            instruction_accounts.len(),
            &mut instruction_accounts,
        );

        // Check that all accounts map to the first occurrence (index 0)
        assert_eq!(
            *dedup_map.first().unwrap(),
            0,
            "account must be a duplicate of itself"
        );
        for idx in dedup_map.iter().skip(1) {
            assert_eq!(*idx, u8::MAX);
        }

        // Check that the first account has combined flags
        let acc = instruction_accounts.first().unwrap();
        assert_eq!(acc.index_in_transaction, 0);
        assert!(
            acc.is_signer(),
            "Should be signer because of second account"
        );
        assert!(
            acc.is_writable(),
            "Should be writable because of first account"
        );

        // Check that the other accounts have the same flags as the first
        let acc = instruction_accounts.get(1).unwrap();
        assert_eq!(acc.index_in_transaction, 0);
        assert!(acc.is_signer());
        assert!(acc.is_writable());

        let acc = instruction_accounts.get(2).unwrap();
        assert_eq!(acc.index_in_transaction, 0);
        assert!(acc.is_signer());
        assert!(acc.is_writable());
    }

    #[test_case(false; "simd_582_disabled")]
    #[test_case(true; "simd_582_enabled")]
    fn test_max_instruction_trace_len_exceeded(fail_early: bool) {
        const IX_TRACE_CAPACITY: usize = 5;
        let transaction_accounts = vec![(Pubkey::new_unique(), AccountSharedData::default()); 3];

        for number_of_top_level_instructions in 4..=5 {
            // Simulate a trace capacity of 5
            let mut transaction_context = TransactionContext::new(
                transaction_accounts.clone(),
                Rent::default(),
                6,
                IX_TRACE_CAPACITY,
                number_of_top_level_instructions,
            );

            // Configure top-level instructions
            for idx_to_configure in 0..number_of_top_level_instructions {
                transaction_context
                    .configure_instruction_at_index(
                        idx_to_configure,
                        0,
                        vec![InstructionAccount::new(1, false, false)],
                        vec![0; 3],
                        Vec::new().into(),
                        None,
                    )
                    .unwrap();
            }

            // Execute instructions
            let mut pushed_ixs: usize = 0;
            let mut ix_in_trace = number_of_top_level_instructions;
            for ix_num in 0..number_of_top_level_instructions {
                let result = transaction_context.push(fail_early);
                pushed_ixs = pushed_ixs.saturating_add(1);
                if !fail_early && pushed_ixs > IX_TRACE_CAPACITY {
                    assert_eq!(pushed_ixs, IX_TRACE_CAPACITY.saturating_add(1));
                    assert_eq!(
                        transaction_context.number_of_called_instructions_in_trace(),
                        IX_TRACE_CAPACITY
                    );
                    assert_eq!(
                        result,
                        Err(InstructionError::MaxInstructionTraceLengthExceeded)
                    );
                    break;
                } else {
                    assert!(result.is_ok());
                }

                // Two first ixs perform a CPI
                if ix_num < 2 {
                    transaction_context
                        .configure_next_cpi_for_tests(
                            0,
                            vec![InstructionAccount::new(2, false, false)],
                            Vec::new(),
                        )
                        .unwrap();

                    ix_in_trace = ix_in_trace.saturating_add(1);
                    pushed_ixs = pushed_ixs.saturating_add(1);
                    let result = transaction_context.push(fail_early);
                    if fail_early && ix_in_trace > IX_TRACE_CAPACITY {
                        assert_eq!(ix_in_trace, IX_TRACE_CAPACITY.saturating_add(1));
                        assert_eq!(
                            transaction_context
                                .transaction_frame
                                .total_number_of_instructions_in_trace
                                as usize,
                            IX_TRACE_CAPACITY.saturating_add(1)
                        );
                        assert_eq!(
                            result,
                            Err(InstructionError::MaxInstructionTraceLengthExceeded)
                        );
                        break;
                    } else {
                        assert!(result.is_ok());
                    }
                    transaction_context.pop().unwrap();
                }
                transaction_context.pop().unwrap();
            }
        }
    }

    #[test_case(false; "simd_582_disabled")]
    #[test_case(true; "simd_582_enabled")]
    fn test_max_instruction_trace_len_exceeded_64_ixs(fail_early: bool) {
        let transaction_accounts = vec![(Pubkey::new_unique(), AccountSharedData::default()); 3];

        // Simulate a trace capacity of 5
        let mut transaction_context = TransactionContext::new(
            transaction_accounts.clone(),
            Rent::default(),
            6,
            MAX_INSTRUCTION_TRACE_LENGTH,
            MAX_INSTRUCTION_TRACE_LENGTH,
        );

        // Configure top-level instructions
        for idx_to_configure in 0..MAX_INSTRUCTION_TRACE_LENGTH {
            transaction_context
                .configure_instruction_at_index(
                    idx_to_configure,
                    0,
                    vec![InstructionAccount::new(1, false, false)],
                    vec![0; 3],
                    Vec::new().into(),
                    None,
                )
                .unwrap();
        }

        // Execute first top level instruction
        transaction_context.push(fail_early).unwrap();
        // It invokes a program
        transaction_context
            .configure_next_cpi_for_tests(
                0,
                vec![InstructionAccount::new(2, false, false)],
                Vec::new(),
            )
            .unwrap();

        let result = transaction_context.push(fail_early);
        if fail_early {
            assert_eq!(
                result,
                Err(InstructionError::MaxInstructionTraceLengthExceeded)
            );
        } else {
            assert!(result.is_ok());
        }
    }
}

/// Tests for account growth through the access violation handler.
///
/// The handler is driven as during program execution, through sbpf's
/// `map_with_access_violation_handler`, which calls the handler on a copy of the region, retries
/// the access once, and installs the copy in the mapping if the retry succeeds.
///
/// After every access, the account's region in the mapping is expected to cover exactly the
/// account's current data (same length and, with direct mapping, the same host buffer).
#[cfg(all(test, not(target_arch = "sbf"), not(target_arch = "bpf")))]
#[expect(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
mod access_violation_handler_tests {
    use {
        super::*,
        crate::MAX_ACCOUNT_DATA_GROWTH_PER_INSTRUCTION,
        solana_sbpf::{
            ebpf::MM_INPUT_START,
            memory_region::{MemoryMapping, map_with_access_violation_handler},
            program::SBPFVersion,
            vm::Config,
        },
        std::ptr::NonNull,
        test_case::test_case,
    };

    /// Address space reserved past an account's data for it to grow into (ABI V1).
    const REALLOC_PADDING: usize = MAX_ACCOUNT_DATA_GROWTH_PER_INSTRUCTION;
    const MAX_LEN: usize = MAX_ACCOUNT_DATA_LEN as usize;
    const VADDR: u64 = MM_INPUT_START;

    struct MockVm {
        mapping: Option<MemoryMapping>,
    }

    impl ContextObject for MockVm {
        fn consume(&mut self, _amount: u64) {}
        fn get_remaining(&self) -> u64 {
            u64::MAX
        }
        fn active_mapping_ptr(&mut self) -> NonNull<MemoryMapping> {
            NonNull::from(self.mapping.as_mut().unwrap())
        }
    }

    struct Setup {
        transaction_context: TransactionContext<'static>,
        vm: MockVm,
        direct_mapping: bool,
        /// Keeps the account's buffer shared, if requested.
        _other_owner: Option<AccountSharedData>,
        /// Backing memory of the serialized region (without direct mapping) and of the next region.
        _serialized: Vec<u8>,
        _next: Box<[u8; 16]>,
    }

    #[derive(Debug, PartialEq, Eq)]
    struct State {
        data_ptr: *const u8,
        data_len: usize,
        is_shared: bool,
        resize_delta: i64,
    }

    impl Setup {
        /// One writable account of `len` bytes, mapped at `VADDR` with a reserved window of
        /// `len + REALLOC_PADDING`, followed by the next region.
        fn new(len: usize, shared: bool, direct_mapping: bool, resize_delta: i64) -> Self {
            let account =
                AccountSharedData::new_with_data(1, vec![0xAB_u8; len], &Pubkey::new_unique());
            let other_owner = shared.then(|| account.clone());
            let transaction_context = TransactionContext::new(
                vec![(Pubkey::new_unique(), account)],
                Rent::default(),
                1,
                1,
                1,
            );
            let accounts = transaction_context.accounts();
            accounts
                .update_accounts_resize_delta(0, resize_delta as usize)
                .unwrap();

            let mut serialized = Vec::new();
            let mut region = if direct_mapping {
                // As `create_memory_region_of_account` in program-runtime.
                let account = accounts.try_borrow(0).unwrap();
                if shared {
                    MemoryRegion::new(&raw const account.data()[..], VADDR)
                } else {
                    let data = account.data();
                    MemoryRegion::new(
                        std::ptr::slice_from_raw_parts_mut(data.as_ptr() as *mut u8, data.len()),
                        VADDR,
                    )
                }
            } else {
                // Serialized copy with the padding the handler may grow into.
                serialized = vec![0xAB_u8; len + REALLOC_PADDING];
                MemoryRegion::new(&raw mut serialized[..len], VADDR)
            };
            region.access_violation_handler_payload = Some(0);
            let mut next = Box::new([0_u8; 16]);
            let next_region =
                MemoryRegion::new(&raw mut next[..], VADDR + (len + REALLOC_PADDING) as u64);

            let config = Config {
                aligned_memory_mapping: false,
                ..Config::default()
            };
            let handler = transaction_context.access_violation_handler(true, direct_mapping);
            let mapping = unsafe {
                MemoryMapping::new_with_access_violation_handler(
                    vec![MemoryRegion::new_empty(0), region, next_region],
                    &config,
                    SBPFVersion::V3,
                    handler,
                )
                .unwrap()
            };
            Self {
                transaction_context,
                vm: MockVm {
                    mapping: Some(mapping),
                },
                direct_mapping,
                _other_owner: other_owner,
                _serialized: serialized,
                _next: next,
            }
        }

        /// A store of `len` bytes at offset `offset` of the account, as done by a program.
        fn store(&mut self, offset: usize, len: u64) -> bool {
            let result: Result<_, _> = map_with_access_violation_handler(
                &mut self.vm,
                AccessType::Store,
                VADDR + offset as u64,
                len,
            )
            .into();
            self.assert_region_matches_account();
            result.is_ok()
        }

        fn state(&self) -> State {
            let accounts = self.transaction_context.accounts();
            let account = accounts.try_borrow_mut(0).unwrap();
            State {
                data_ptr: account.data().as_ptr(),
                data_len: account.data().len(),
                is_shared: account.is_shared(),
                resize_delta: accounts.resize_delta(),
            }
        }

        fn assert_region_matches_account(&self) {
            let (_, region) = self
                .vm
                .mapping
                .as_ref()
                .unwrap()
                .find_region(VADDR)
                .unwrap();
            let accounts = self.transaction_context.accounts();
            let account = accounts.try_borrow(0).unwrap();
            assert_eq!(
                region.len(),
                account.data().len(),
                "region length differs from the account's data length",
            );
            if self.direct_mapping {
                assert_eq!(
                    region.host_buffer().ptr() as *const u8,
                    account.data().as_ptr(),
                    "region does not map the account's data buffer",
                );
            }
        }

        fn into_touched(self) -> bool {
            drop(self.vm); // Drops the handler, which holds a reference to the accounts.
            ExecutionRecord::from(self.transaction_context).touched_flags[0]
        }
    }

    /// How the account is mapped into the VM.
    #[derive(Clone, Copy, Debug)]
    enum Mapping {
        /// Direct mapping of the account's own (unique) buffer, writable.
        Direct,
        /// Direct mapping of a buffer shared with another owner (copy-on-write), read-only.
        DirectShared,
        /// No direct mapping: a serialized copy with padding to grow into.
        Serialized,
    }

    impl Setup {
        fn with(len: usize, mapping: Mapping, resize_delta: i64) -> Self {
            match mapping {
                Mapping::Direct => Self::new(len, false, true, resize_delta),
                Mapping::DirectShared => Self::new(len, true, true, resize_delta),
                Mapping::Serialized => Self::new(len, false, false, resize_delta),
            }
        }
    }

    /// Growth beyond the limits: the store is inside the reserved window but does not fit within
    /// `MAX_ACCOUNT_DATA_LEN` or the remaining growth budget of the transaction. The store fails,
    /// and the account, the budget and the touched flag are left as they were.
    #[test_case(MAX_LEN - 2, 0, MAX_LEN + 1, Mapping::Direct ; "max account len, direct")]
    #[test_case(MAX_LEN - 2, 0, MAX_LEN + 1, Mapping::DirectShared ; "max account len, direct shared")]
    #[test_case(MAX_LEN - 2, 0, MAX_LEN + 1, Mapping::Serialized ; "max account len, serialized")]
    #[test_case(0x100, MAX_ACCOUNT_DATA_GROWTH_PER_TRANSACTION - 0x10, 0x110, Mapping::Direct ; "budget partially left, direct")]
    #[test_case(0x100, MAX_ACCOUNT_DATA_GROWTH_PER_TRANSACTION - 0x10, 0x110, Mapping::DirectShared ; "budget partially left, direct shared")]
    #[test_case(0x100, MAX_ACCOUNT_DATA_GROWTH_PER_TRANSACTION - 0x10, 0x110, Mapping::Serialized ; "budget partially left, serialized")]
    #[test_case(0x100, MAX_ACCOUNT_DATA_GROWTH_PER_TRANSACTION, 0x100, Mapping::Direct ; "budget exhausted, direct")]
    #[test_case(0x100, MAX_ACCOUNT_DATA_GROWTH_PER_TRANSACTION, 0x100, Mapping::DirectShared ; "budget exhausted, direct shared")]
    #[test_case(0x100, MAX_ACCOUNT_DATA_GROWTH_PER_TRANSACTION, 0x100, Mapping::Serialized ; "budget exhausted, serialized")]
    fn test_growth_beyond_limits(len: usize, resize_delta: i64, offset: usize, mapping: Mapping) {
        assert!(offset < len + REALLOC_PADDING); // Inside the reserved window.
        let mut setup = Setup::with(len, mapping, resize_delta);
        let before = setup.state();
        assert!(!setup.store(offset, 1), "store at {offset:#x} must fail");
        assert_eq!(setup.state(), before, "account or budget changed");
        assert!(!setup.into_touched(), "account touched");
    }

    /// Growth beyond the limits, for an account that a previous store has un-shared.
    #[test]
    fn test_growth_beyond_limits_after_unshare() {
        let mut setup = Setup::with(MAX_LEN - 2, Mapping::DirectShared, 0);
        assert!(setup.store(0, 1));
        let before = setup.state();
        assert!(!before.is_shared);
        assert!(!setup.store(MAX_LEN + 1, 1));
        assert_eq!(setup.state(), before);
    }

    /// Growth within the limits: the account grows to the largest length the limits allow, the
    /// budget is charged, the account is touched, and the region in the mapping covers the grown
    /// data.
    #[test_case(0x100, 0, 0x100, 0x100 + REALLOC_PADDING, Mapping::Direct ; "to the window, direct")]
    #[test_case(0x100, 0, 0x100, 0x100 + REALLOC_PADDING, Mapping::DirectShared ; "to the window, direct shared")]
    #[test_case(0x100, 0, 0x100, 0x100 + REALLOC_PADDING, Mapping::Serialized ; "to the window, serialized")]
    #[test_case(0x100, MAX_ACCOUNT_DATA_GROWTH_PER_TRANSACTION - 0x10, 0x10F, 0x110, Mapping::Direct ; "to the budget, direct")]
    #[test_case(0x100, MAX_ACCOUNT_DATA_GROWTH_PER_TRANSACTION - 0x10, 0x10F, 0x110, Mapping::DirectShared ; "to the budget, direct shared")]
    #[test_case(0x100, MAX_ACCOUNT_DATA_GROWTH_PER_TRANSACTION - 0x10, 0x10F, 0x110, Mapping::Serialized ; "to the budget, serialized")]
    #[test_case(MAX_LEN - 2, 0, MAX_LEN - 1, MAX_LEN, Mapping::Direct ; "to max account len, direct")]
    #[test_case(MAX_LEN - 2, 0, MAX_LEN - 1, MAX_LEN, Mapping::DirectShared ; "to max account len, direct shared")]
    #[test_case(MAX_LEN - 2, 0, MAX_LEN - 1, MAX_LEN, Mapping::Serialized ; "to max account len, serialized")]
    fn test_growth_within_limits(
        len: usize,
        resize_delta: i64,
        offset: usize,
        grown_len: usize,
        mapping: Mapping,
    ) {
        let mut setup = Setup::with(len, mapping, resize_delta);
        assert!(setup.store(offset, 1), "store at {offset:#x} must succeed");
        let after = setup.state();
        assert_eq!(after.data_len, grown_len);
        assert_eq!(after.resize_delta, resize_delta + (grown_len - len) as i64);
        assert!(!after.is_shared);
        assert!(setup.into_touched());
    }

    /// A store inside the current length of a shared account un-shares it and is served.
    #[test]
    fn test_store_to_shared_account_unshares() {
        let mut setup = Setup::with(0x100, Mapping::DirectShared, 0);
        assert!(setup.store(0x10, 8));
        let after = setup.state();
        assert_eq!(after.data_len, 0x100);
        assert_eq!(after.resize_delta, 0);
        assert!(!after.is_shared);
        assert!(setup.into_touched());
    }
}
