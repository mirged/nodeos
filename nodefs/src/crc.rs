//! CRC-32C (Castagnoli), the checksum on every NodeFS block.
//!
//! Castagnoli rather than the IEEE polynomial NXF uses: it detects more of
//! the error patterns storage produces, and it is the one hardware computes
//! (SSE 4.2's `crc32`), should this ever need to be faster than a table.

const POLY: u32 = 0x82F6_3B78; // reflected 0x1EDC6F41

const TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut index = 0;
    while index < 256 {
        let mut crc = index as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ POLY } else { crc >> 1 };
            bit += 1;
        }
        table[index] = crc;
        index += 1;
    }
    table
};

/// CRC-32C of `bytes`.
pub fn crc32c(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for byte in bytes {
        crc = TABLE[((crc ^ *byte as u32) & 0xFF) as usize] ^ (crc >> 8);
    }
    !crc
}

#[cfg(test)]
mod tests {
    #[test]
    fn known_answer() {
        // The check value from the CRC catalogue for CRC-32/ISCSI.
        assert_eq!(super::crc32c(b"123456789"), 0xE306_9283);
    }
}
