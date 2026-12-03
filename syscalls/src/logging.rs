use {super::*, crate::translate, solana_sbpf::vm::ContextObject};

/// Log a user's info message
pub struct SyscallLog {}
impl BuiltinFunctionDefinition<InvokeContext<'_, '_>> for SyscallLog {
    type Error = Error;
    fn rust(
        invoke_context: &mut InvokeContext<'_, '_>,
        addr: u64,
        len: u64,
        _arg3: u64,
        _arg4: u64,
        _arg5: u64,
    ) -> Result<u64, Error> {
        let cost = invoke_context
            .get_execution_cost()
            .syscall_base_cost
            .max(len);
        invoke_context.consume_checked(cost)?;

        let abi = invoke_context.abi();
        let log_collector = invoke_context.get_log_collector();
        translate!(
            invoke_context,
            abi,
            let buffer: (&[u8]) = map(addr, len)?;
        );
        match from_utf8(buffer) {
            Ok(message) => {
                stable_log::program_log(&log_collector, message);
                Ok(0)
            }
            Err(err) => Err(SyscallError::InvalidString(err, buffer.to_vec()).into()),
        }
    }
}

/// Log 5 64-bit values
pub struct SyscallLogU64 {}
impl BuiltinFunctionDefinition<InvokeContext<'_, '_>> for SyscallLogU64 {
    type Error = Error;
    fn rust(
        invoke_context: &mut InvokeContext<'_, '_>,
        arg1: u64,
        arg2: u64,
        arg3: u64,
        arg4: u64,
        arg5: u64,
    ) -> Result<u64, Error> {
        let cost = invoke_context.get_execution_cost().log_64_units;
        invoke_context.consume_checked(cost)?;

        stable_log::program_log(
            &invoke_context.get_log_collector(),
            &format!("{arg1:#x}, {arg2:#x}, {arg3:#x}, {arg4:#x}, {arg5:#x}"),
        );
        Ok(0)
    }
}

/// Log current compute consumption
pub struct SyscallLogBpfComputeUnits {}
impl BuiltinFunctionDefinition<InvokeContext<'_, '_>> for SyscallLogBpfComputeUnits {
    type Error = Error;
    fn rust(
        invoke_context: &mut InvokeContext<'_, '_>,
        _arg1: u64,
        _arg2: u64,
        _arg3: u64,
        _arg4: u64,
        _arg5: u64,
    ) -> Result<u64, Error> {
        let cost = invoke_context.get_execution_cost().syscall_base_cost;
        invoke_context.consume_checked(cost)?;

        ic_logger_msg!(
            invoke_context.get_log_collector(),
            "Program consumption: {} units remaining",
            invoke_context.get_remaining(),
        );
        Ok(0)
    }
}

/// Log a [`Pubkey`] as a base58 string
pub struct SyscallLogPubkey {}
impl BuiltinFunctionDefinition<InvokeContext<'_, '_>> for SyscallLogPubkey {
    type Error = Error;
    fn rust(
        invoke_context: &mut InvokeContext<'_, '_>,
        pubkey_addr: u64,
        _arg2: u64,
        _arg3: u64,
        _arg4: u64,
        _arg5: u64,
    ) -> Result<u64, Error> {
        let cost = invoke_context.get_execution_cost().log_pubkey_units;
        invoke_context.consume_checked(cost)?;

        let abi = invoke_context.abi();
        translate!(
            invoke_context,
            abi,
            let pubkey: (&Pubkey) = map(pubkey_addr)?;
        );
        stable_log::program_log(&invoke_context.get_log_collector(), &pubkey.to_string());
        Ok(0)
    }
}

/// Log data handling
pub struct SyscallLogData {}
impl BuiltinFunctionDefinition<InvokeContext<'_, '_>> for SyscallLogData {
    type Error = Error;
    fn rust(
        invoke_context: &mut InvokeContext<'_, '_>,
        addr: u64,
        len: u64,
        _arg3: u64,
        _arg4: u64,
        _arg5: u64,
    ) -> Result<u64, Error> {
        let syscall_base_cost = invoke_context.get_execution_cost().syscall_base_cost;

        invoke_context.consume_checked(syscall_base_cost)?;

        let abi = invoke_context.abi();
        translate!(
            invoke_context,
            abi,
            let untranslated_fields: (&[VmSlice<u8>]) = map(addr, len)?;
        );

        let cost = syscall_base_cost.saturating_mul(untranslated_fields.len() as u64);
        invoke_context.consume_checked(cost)?;
        let cost = untranslated_fields
            .iter()
            .fold(0u64, |total, e| total.saturating_add(e.len() as u64));
        invoke_context.consume_checked(cost)?;

        let log_collector = invoke_context.get_log_collector();

        stable_log::program_data(&log_collector, &untranslated_fields);

        Ok(0)
    }
}
