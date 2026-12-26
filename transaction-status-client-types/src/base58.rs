//! Base58 encoding for variable-length payloads such as instruction data.
//!
//! `bs58::encode` carries every input byte through every output digit, which
//! is too slow for the multi-kilobyte instruction data that v1 transactions
//! allow. [`encode`] produces the same output while working on 4 input bytes
//! and 5 output digits at a time, so it does about 20 times less work.

const ALPHABET: &[u8; 58] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";

/// Number of base58 digits held by one limb.
const LIMB_DIGITS: usize = 5;
/// `58^LIMB_DIGITS`, the largest power of 58 that still leaves room in a `u64`
/// for a limb shifted left by one 32-bit input word.
const LIMB_BASE: u64 = 58u64.pow(LIMB_DIGITS as u32);
/// Number of input bytes absorbed per pass over the limbs.
const WORD_BYTES: usize = 4;

/// Encodes `data` as a base58 string using the Bitcoin alphabet.
///
/// The output is byte-identical to `bs58::encode(data).into_string()`.
pub fn encode(data: &[u8]) -> String {
    let leading_zeros = data.iter().take_while(|&&byte| byte == 0).count();
    let number = &data[leading_zeros..];

    // `number` as a little-endian integer in base `LIMB_BASE`. A limb holds
    // more than 3 bytes, so `len / 3 + 1` limbs are always enough.
    let mut limbs: Vec<u32> = Vec::with_capacity((number.len() / 3).saturating_add(1));

    // Split off a short leading word so that the rest is whole words.
    let (head, words) = number.as_rchunks::<WORD_BYTES>();
    let head = head
        .iter()
        .fold(0u32, |word, &byte| (word << 8) | u32::from(byte));
    let words = words.iter().map(|&word| u32::from_be_bytes(word));

    // limbs = limbs * 2^32 + word, once per input word.
    for word in std::iter::once(head).chain(words) {
        let mut carry = u64::from(word);
        for limb in limbs.iter_mut() {
            let value = (u64::from(*limb) << 32) | carry;
            *limb = (value % LIMB_BASE) as u32;
            carry = value / LIMB_BASE;
        }
        while carry > 0 {
            limbs.push((carry % LIMB_BASE) as u32);
            carry /= LIMB_BASE;
        }
    }

    let mut encoded = String::with_capacity(
        limbs
            .len()
            .saturating_mul(LIMB_DIGITS)
            .saturating_add(leading_zeros),
    );
    encoded.extend(std::iter::repeat_n(char::from(ALPHABET[0]), leading_zeros));

    // The most significant limb is never zero, but it may have fewer than
    // `LIMB_DIGITS` digits. Every other limb is zero-padded to full width.
    let mut limbs = limbs.into_iter().rev();
    if let Some(most_significant) = limbs.next() {
        let digits = limb_digits(most_significant);
        let padding = digits.iter().take_while(|&&digit| digit == 0).count();
        push_digits(&mut encoded, &digits[padding..]);
    }
    for limb in limbs {
        push_digits(&mut encoded, &limb_digits(limb));
    }
    encoded
}

/// Splits a limb into its base58 digits, most significant first.
fn limb_digits(mut limb: u32) -> [u8; LIMB_DIGITS] {
    let mut digits = [0; LIMB_DIGITS];
    for digit in digits.iter_mut().rev() {
        *digit = (limb % 58) as u8;
        limb /= 58;
    }
    digits
}

fn push_digits(encoded: &mut String, digits: &[u8]) {
    encoded.extend(
        digits
            .iter()
            .map(|&digit| char::from(ALPHABET[usize::from(digit)])),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deterministic pseudo-random bytes, so that failures are reproducible.
    fn random_bytes(len: usize, seed: u64) -> Vec<u8> {
        let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state as u8
            })
            .collect()
    }

    #[track_caller]
    fn assert_matches_bs58(data: &[u8]) {
        assert_eq!(encode(data), bs58::encode(data).into_string());
    }

    #[test]
    fn test_encode_known_values() {
        assert_eq!(encode(&[]), "");
        assert_eq!(encode(&[0]), "1");
        assert_eq!(encode(&[0, 0, 0]), "111");
        assert_eq!(encode(&[57]), "z");
        assert_eq!(encode(&[58]), "21");
        assert_eq!(encode(b"Hello World!"), "2NEpo7TZRRrLZSi2U");
        assert_eq!(encode(&[0, 0, 0x28, 0x7f, 0xb4, 0xcd]), "11233QC4");
    }

    #[test]
    fn test_encode_matches_bs58_for_random_data() {
        // Every short length, then a sample of every alignment of the leading
        // word up to the largest instruction data a v1 transaction can carry.
        for len in (0..=512).chain((513..=4096).step_by(61)).chain([4096]) {
            assert_matches_bs58(&random_bytes(len, len as u64));
        }
    }

    #[test]
    fn test_encode_matches_bs58_with_leading_zeros() {
        for leading_zeros in 0..=9 {
            for len in 0..=64 {
                let mut data = vec![0; leading_zeros];
                data.extend(random_bytes(len, (leading_zeros * 100 + len) as u64));
                assert_matches_bs58(&data);
            }
        }
    }

    #[test]
    fn test_encode_matches_bs58_at_limb_boundaries() {
        // Uniform bytes exercise the carries that random data rarely hits:
        // all zeros, values just above a power of 256, and all ones.
        for len in 0..=300 {
            assert_matches_bs58(&vec![0; len]);
            assert_matches_bs58(&vec![0xff; len]);

            let mut power_of_256 = vec![0; len];
            power_of_256.insert(0, 1);
            assert_matches_bs58(&power_of_256);

            let mut zero_low_word = random_bytes(len, len as u64);
            zero_low_word.extend([0; 8]);
            assert_matches_bs58(&zero_low_word);
        }
    }

    #[test]
    fn test_encode_matches_bs58_for_small_values() {
        // Every value around the limb base and the 32-bit word boundary.
        let around_limb_base = LIMB_BASE.saturating_sub(1000)..LIMB_BASE.saturating_add(1000);
        let around_word = (u64::from(u32::MAX) - 1000)..(u64::from(u32::MAX) + 1000);
        for value in (0..5000).chain(around_limb_base).chain(around_word) {
            let bytes = value.to_be_bytes();
            for start in 0..bytes.len() {
                assert_matches_bs58(&bytes[start..]);
            }
        }
    }
}
