use vogls_bits::BitsRef;

/// Whether any of the `plusargs` starts with the string held by `name`.
pub fn test_plusargs(plusargs: &[String], name: BitsRef<'_>) -> bool {
    let name = name
        .as_special_to_zero()
        .be_byte_planes_iter()
        .map(|(val, _)| val)
        .skip_while(|&b| b == 0)
        .collect::<Vec<u8>>();
    plusargs.iter().any(|s| s.as_bytes().starts_with(&name))
}
