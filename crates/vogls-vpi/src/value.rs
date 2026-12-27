//! Conversions between [`Bits`] and the VPI value formats.

use vogls::bits::Mode;
use vogls::bits::parse::{parse_bits_binary, parse_bits_hexadecimal, parse_bits_octal};
use vogls::{Bits, BitsFormatBase, BitsFormatOptions, BitsFormatWidth, VectorSize};
use vogls_verilog::number::parse_decimal_bits;

use crate::ffi::s_vpi_vecval;

/// The bits as a string of digits, with all leading zeros unless `base` is decimal.
pub fn to_digits(bits: &Bits, base: BitsFormatBase, signed: bool) -> String {
    let options = BitsFormatOptions {
        prefix: false,
        base,
        separator: None,
        signed,
        align: None,
        fill: '0',
        width: match base {
            BitsFormatBase::Decimal => BitsFormatWidth::Shrink,
            _ => BitsFormatWidth::Expand,
        },
    };
    bits.display(&options).to_string()
}

/// Bits of `size` from a string of digits, as in a Verilog literal. Only a decimal can be negative.
///
/// This also accepts the other values of a VHDL `std_logic`, which cocotb can write: `L` and `H` are
/// `0` and `1`, and `U`, `W` and `-` are `x`.
pub fn from_digits(size: VectorSize, s: &str, base: BitsFormatBase) -> Option<Bits> {
    let parse = match base {
        BitsFormatBase::Decimal => return from_decimal(size, s),
        BitsFormatBase::Binary => parse_bits_binary,
        BitsFormatBase::Octal => parse_bits_octal,
        BitsFormatBase::LowerHex | BitsFormatBase::UpperHex => parse_bits_hexadecimal,
    };
    let digits = s.chars().map(|c| match c {
        'l' | 'L' => '0',
        'h' | 'H' => '1',
        'u' | 'U' | 'w' | 'W' | '-' => 'x',
        _ => c,
    });
    parse(&digits.collect::<String>(), size).ok()
}

fn from_decimal(size: VectorSize, s: &str) -> Option<Bits> {
    let s = s.trim();
    let (is_negative, digits) = match s.strip_prefix('-') {
        Some(digits) => (true, digits),
        None => (false, s),
    };
    match digits {
        "x" | "X" => return Some(Bits::new_unknown(size)),
        "z" | "Z" => return Some(Bits::new_high_impedance(size)),
        _ => {}
    }
    // `parse_decimal_bits` expects that the tokenizer already checked the digits.
    if !digits.starts_with(|c: char| c.is_ascii_digit())
        || !digits.bytes().all(|c| c.is_ascii_digit() || c == b'_')
    {
        return None;
    }
    let bits = parse_decimal_bits(digits, Some(size)).ok()?;
    Some(if is_negative {
        bits.sign_invert()
    } else {
        bits
    })
}

/// The low 32 bits, with special bits read as `0`, sign extended from a narrower `signed` value.
pub fn to_int(bits: &Bits, signed: bool) -> i32 {
    let bits = bits.special_to_zero();
    let size = VectorSize::new(32).unwrap();
    let bits = if signed {
        bits.truncate_or_sign_extend(size)
    } else {
        bits.truncate_or_zero_extend(size)
    };
    bits.extract_u32().unwrap() as i32
}

/// Bits of `size` from a 32-bit integer, sign extended when it is negative.
pub fn from_int(size: VectorSize, value: i32) -> Bits {
    Bits::new_u32(value as u32).truncate_or_sign_extend(size)
}

/// The bits as `ceil(size / 32)` VPI vector values, from the least significant word.
pub fn to_vecvals(bits: &Bits) -> Vec<s_vpi_vecval> {
    let size = bits.size().get();
    let data = bits.as_data_ref();
    let (val, spc) = data.to_u64_slices();
    (0..size.div_ceil(32))
        .map(|i| {
            let half = |words: &[u64]| (words[(i / 2) as usize] >> (32 * (i % 2))) as u32;
            let mask = u32::MAX >> (32 - (size - 32 * i).min(32));
            // `x` and `z` have a cleared `spc` bit, and are told apart by `val`: 0 for `x`. In a
            // vector value they have a set `bval` bit, and `aval` is 1 for `x`.
            let bval = spc.map_or(0, |spc| !half(spc) & mask);
            let aval = (half(val) & mask) ^ bval;
            s_vpi_vecval {
                aval: aval as i32,
                bval: bval as i32,
            }
        })
        .collect()
}

/// Bits of `size` from VPI vector values.
pub fn from_vecvals(size: VectorSize, words: &[s_vpi_vecval]) -> Bits {
    // See `to_vecvals`.
    let spc = |word: &s_vpi_vecval| !word.bval as u32;
    let val = |word: &s_vpi_vecval| (word.aval ^ word.bval) as u32;
    if size <= Mode::FourValue.max_inline_size() {
        return Bits::from_four_value_u64(size, spc(&words[0]), val(&words[0]));
    }
    let join = |half: &dyn Fn(&s_vpi_vecval) -> u32, pair: &[s_vpi_vecval]| {
        let high = pair.get(1).map_or(0, half);
        u64::from(half(&pair[0])) | u64::from(high) << 32
    };
    let spc = words.chunks(2).map(|pair| join(&spc, pair));
    let val = words.chunks(2).map(|pair| join(&val, pair));
    Bits::from_boxed_slice(Mode::FourValue, size, spc.chain(val).collect())
}

/// Bits of `size` from a string, with 8 bits per character and the last character in the
/// least significant byte.
pub fn from_string(size: VectorSize, s: &str) -> Option<Bits> {
    Some(Bits::load_from_str(s)?.truncate_or_zero_extend(size))
}

/// The bits as a string with 8 bits per character and special bits read as `0`, without NUL
/// characters.
pub fn to_string(bits: &Bits) -> String {
    let bits = bits.special_to_zero();
    let bytes: Vec<u8> = bits.be_byte_planes_iter().map(|(val, _)| val).collect();
    String::from_utf8_lossy(&bytes).replace('\0', "")
}

#[cfg(test)]
mod tests {
    use super::*;

    use BitsFormatBase::{Binary, Decimal, LowerHex, Octal};

    fn size(n: u32) -> VectorSize {
        VectorSize::new(n).unwrap()
    }

    fn bin(bits: &Bits) -> String {
        to_digits(bits, Binary, false)
    }

    #[test]
    fn digits() {
        let bits = from_digits(size(12), "a5f", LowerHex).unwrap();
        assert_eq!(bin(&bits), "101001011111");
        assert_eq!(to_digits(&bits, LowerHex, false), "a5f");
        assert_eq!(to_digits(&bits, Octal, false), "5137");
        assert_eq!(to_digits(&bits, Decimal, false), "2655");
        assert_eq!(to_digits(&bits, Decimal, true), "-1441");
        let bits = from_digits(size(8), "0001xx0x", Binary).unwrap();
        assert_eq!(to_digits(&bits, LowerHex, false), "1X");
        assert_eq!(to_digits(&bits, Decimal, false), "X");
    }

    #[test]
    fn digits_of_another_size() {
        let parse = |n, s| bin(&from_digits(size(n), s, Binary).unwrap());
        assert_eq!(parse(8, "101"), "00000101");
        assert_eq!(parse(2, "1101"), "01");
        assert_eq!(parse(4, "x1"), "xxx1");
        assert_eq!(parse(8, "1010_0101"), "10100101");
    }

    #[test]
    fn std_logic() {
        let bits = from_digits(size(9), "01xzLHUW-", Binary).unwrap();
        assert_eq!(bin(&bits), "01xz01xxx");
    }

    #[test]
    fn malformed_digits() {
        for base in [Binary, Octal, LowerHex, Decimal] {
            for s in ["", "_", "1g", "1 0", "é"] {
                assert_eq!(from_digits(size(8), s, base), None, "{s:?}");
            }
        }
        assert_eq!(from_digits(size(8), "1a", Decimal), None);
        assert_eq!(from_digits(size(8), "--1", Decimal), None);
    }

    #[test]
    fn decimals() {
        let parse = |n, s| from_digits(size(n), s, Decimal).unwrap();
        assert_eq!(to_int(&parse(8, "200"), false), 200);
        assert_eq!(bin(&parse(8, "-1")), "11111111");
        assert_eq!(bin(&parse(70, "-1")), "1".repeat(70));
        assert_eq!(bin(&parse(3, "x")), "xxx");
        assert_eq!(bin(&parse(3, "Z")), "zzz");
        let digits = "590295810358705651713";
        assert_eq!(to_digits(&parse(70, digits), Decimal, false), digits);
    }

    #[test]
    fn integers() {
        assert_eq!(bin(&from_int(size(4), 5)), "0101");
        assert_eq!(bin(&from_int(size(40), -1)), "1".repeat(40));
        assert_eq!(bin(&from_int(size(100), -1)), "1".repeat(100));
        assert_eq!(to_int(&from_int(size(32), -7), true), -7);
        let bits = Bits::from_u64(size(4), 0b1010);
        assert_eq!(to_int(&bits, false), 10);
        assert_eq!(to_int(&bits, true), -6);
        let bits = from_digits(size(40), "f0000001x1", LowerHex).unwrap();
        assert_eq!(to_int(&bits, false), 0x101);
    }

    #[test]
    fn vecvals() {
        let bits = from_digits(size(4), "10xz", Binary).unwrap();
        let word = s_vpi_vecval {
            aval: 0b1010,
            bval: 0b0011,
        };
        assert_eq!(to_vecvals(&bits), [word]);
        for n in [1, 31, 32, 33, 64, 65, 96, 100, 128] {
            for digits in ["10xz", "10"] {
                let digits: String = digits.chars().cycle().take(n as usize).collect();
                let bits = from_digits(size(n), &digits, Binary).unwrap();
                let words = to_vecvals(&bits);
                assert_eq!(words.len(), n.div_ceil(32) as usize);
                assert_eq!(bin(&from_vecvals(size(n), &words)), digits);
            }
        }
    }

    #[test]
    fn strings() {
        for n in [16, 24, 100] {
            assert_eq!(to_string(&from_string(size(n), "Hi").unwrap()), "Hi");
        }
        let long = "a string of more than 8 bytes";
        assert_eq!(to_string(&from_string(size(400), long).unwrap()), long);
        assert_eq!(to_string(&from_string(size(8), "Hi").unwrap()), "i");
        assert_eq!(to_string(&from_string(size(8), "").unwrap()), "");
    }
}
