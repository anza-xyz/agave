use solana_instruction_error::InstructionError;

#[cfg_attr(test, derive(Debug, PartialEq))]
pub(crate) enum Version {
    V4OrOlder,
    V5,
}

pub(crate) fn peek_version(data: &[u8]) -> Result<Version, InstructionError> {
    let version_bytes = data
        .first_chunk::<4>()
        .ok_or(InstructionError::InvalidAccountData)?;
    match u32::from_le_bytes(*version_bytes) {
        1..=3 => Ok(Version::V4OrOlder),
        4 => Ok(Version::V5),
        _ => Err(InstructionError::InvalidAccountData),
    }
}

#[cfg(test)]
mod tests {
    use {super::*, test_case::test_case};

    #[test_case(&[], Err(InstructionError::InvalidAccountData); "empty")]
    #[test_case(&[1, 0, 0], Err(InstructionError::InvalidAccountData); "short")]
    #[test_case(&[0, 0, 0, 0], Err(InstructionError::InvalidAccountData); "uninitialized")]
    #[test_case(&[1, 0, 0, 0], Ok(Version::V4OrOlder); "v1_14_11")]
    #[test_case(&[2, 0, 0, 0], Ok(Version::V4OrOlder); "v3")]
    #[test_case(&[3, 0, 0, 0], Ok(Version::V4OrOlder); "v4")]
    #[test_case(&[4, 0, 0, 0], Ok(Version::V5); "v5")]
    #[test_case(&[5, 0, 0, 0], Err(InstructionError::InvalidAccountData); "unknown")]
    #[test_case(&[0, 0, 0, 1], Err(InstructionError::InvalidAccountData); "high byte")]
    fn test_peek_version(data: &[u8], expected: Result<Version, InstructionError>) {
        assert_eq!(peek_version(data), expected);
    }
}
