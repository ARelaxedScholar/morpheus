//! Zero-dependency ISO/IEC 18004 QR Code (Version 1..=10, Byte mode, EC Level L)
//! encoder and compact Unicode half-block terminal renderer.

/// A single QR code version specification for Error Correction Level L.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct VersionSpec {
    version: u8,
    size: usize,
    total_data_codewords: usize,
    ec_per_block: usize,
    group1_blocks: usize,
    group1_data_cw: usize,
    group2_blocks: usize,
    group2_data_cw: usize,
    alignment_centers: &'static [usize],
}

/// ISO/IEC 18004 Table 7, Table 9 (Level L), and Annex E (alignment centers)
/// for Versions 1 through 10.
const VERSION_SPECS: [VersionSpec; 10] = [
    VersionSpec {
        version: 1,
        size: 21,
        total_data_codewords: 19,
        ec_per_block: 7,
        group1_blocks: 1,
        group1_data_cw: 19,
        group2_blocks: 0,
        group2_data_cw: 0,
        alignment_centers: &[],
    },
    VersionSpec {
        version: 2,
        size: 25,
        total_data_codewords: 34,
        ec_per_block: 10,
        group1_blocks: 1,
        group1_data_cw: 34,
        group2_blocks: 0,
        group2_data_cw: 0,
        alignment_centers: &[6, 18],
    },
    VersionSpec {
        version: 3,
        size: 29,
        total_data_codewords: 55,
        ec_per_block: 15,
        group1_blocks: 1,
        group1_data_cw: 55,
        group2_blocks: 0,
        group2_data_cw: 0,
        alignment_centers: &[6, 22],
    },
    VersionSpec {
        version: 4,
        size: 33,
        total_data_codewords: 80,
        ec_per_block: 20,
        group1_blocks: 1,
        group1_data_cw: 80,
        group2_blocks: 0,
        group2_data_cw: 0,
        alignment_centers: &[6, 26],
    },
    VersionSpec {
        version: 5,
        size: 37,
        total_data_codewords: 108,
        ec_per_block: 26,
        group1_blocks: 1,
        group1_data_cw: 108,
        group2_blocks: 0,
        group2_data_cw: 0,
        alignment_centers: &[6, 30],
    },
    VersionSpec {
        version: 6,
        size: 41,
        total_data_codewords: 136,
        ec_per_block: 18,
        group1_blocks: 2,
        group1_data_cw: 68,
        group2_blocks: 0,
        group2_data_cw: 0,
        alignment_centers: &[6, 34],
    },
    VersionSpec {
        version: 7,
        size: 45,
        total_data_codewords: 156,
        ec_per_block: 20,
        group1_blocks: 2,
        group1_data_cw: 78,
        group2_blocks: 0,
        group2_data_cw: 0,
        alignment_centers: &[6, 22, 38],
    },
    VersionSpec {
        version: 8,
        size: 49,
        total_data_codewords: 194,
        ec_per_block: 24,
        group1_blocks: 2,
        group1_data_cw: 97,
        group2_blocks: 0,
        group2_data_cw: 0,
        alignment_centers: &[6, 24, 42],
    },
    VersionSpec {
        version: 9,
        size: 53,
        total_data_codewords: 232,
        ec_per_block: 30,
        group1_blocks: 2,
        group1_data_cw: 116,
        group2_blocks: 0,
        group2_data_cw: 0,
        alignment_centers: &[6, 26, 46],
    },
    VersionSpec {
        version: 10,
        size: 57,
        total_data_codewords: 274,
        ec_per_block: 18,
        group1_blocks: 2,
        group1_data_cw: 68,
        group2_blocks: 2,
        group2_data_cw: 69,
        alignment_centers: &[6, 28, 50],
    },
];

/// Encoded QR code matrix (dark = `true`, light = `false`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QrCode {
    version: u8,
    size: usize,
    modules: Vec<bool>,
}

impl QrCode {
    /// Encode `data` as a Byte-mode, EC-Level-L QR Code (Version 1..=10).
    /// Returns `None` if `data` exceeds Version 10 EC-L Byte-mode capacity (271 bytes).
    pub fn encode_bytes(data: &[u8]) -> Option<Self> {
        let spec = select_version(data.len())?;
        let data_codewords = encode_byte_mode_data(data, spec);
        let final_codewords = interleave_with_ec(&data_codewords, spec);

        let (base_modules, is_function) = build_function_matrix(spec);
        let mut unmasked = base_modules;
        place_data_bits(&mut unmasked, &is_function, spec.size, &final_codewords);

        let mut best_modules = Vec::new();
        let mut best_penalty = u32::MAX;
        for mask in 0u8..8 {
            let mut candidate = unmasked.clone();
            apply_mask(&mut candidate, &is_function, spec.size, mask);
            write_format_info(&mut candidate, spec.size, mask);
            if spec.version >= 7 {
                write_version_info(&mut candidate, spec.size, spec.version);
            }
            let penalty = penalty_score(&candidate, spec.size);
            if penalty < best_penalty {
                best_penalty = penalty;
                best_modules = candidate;
            }
        }

        Some(Self {
            version: spec.version,
            size: spec.size,
            modules: best_modules,
        })
    }

    /// QR Code version (`1..=10`).
    #[cfg(test)]
    pub fn version(&self) -> u8 {
        self.version
    }

    /// Matrix width/height in modules (`4 * version + 17`).
    #[cfg(test)]
    pub fn size(&self) -> usize {
        self.size
    }

    /// Whether module `(row, col)` is dark (`true`) or light (`false`).
    pub fn is_dark(&self, row: usize, col: usize) -> bool {
        debug_assert!(row < self.size && col < self.size);
        self.modules[row * self.size + col]
    }

    /// Render the QR code using compact Unicode half-block characters
    /// (`'█'`, `'▀'`, `'▄'`, `' '`) with an ISO/IEC 18004 4-module quiet zone
    /// so phone cameras reliably scan it from a dark terminal.
    pub fn render_unicode(&self) -> String {
        let quiet = 4usize;
        let total = self.size + quiet * 2;
        let is_dark_padded = |r: usize, c: usize| -> bool {
            if r < quiet || c < quiet || r >= quiet + self.size || c >= quiet + self.size {
                false
            } else {
                self.is_dark(r - quiet, c - quiet)
            }
        };

        let mut out = String::new();
        let mut r = 0;
        while r < total {
            for c in 0..total {
                let top_dark = is_dark_padded(r, c);
                let bot_dark = if r + 1 < total {
                    is_dark_padded(r + 1, c)
                } else {
                    false
                };
                // Foreground = light module / quiet zone, background = dark module
                // (optimal contrast on dark terminals; cameras also scan inverted polarity).
                let ch = match (top_dark, bot_dark) {
                    (false, false) => '█',
                    (false, true) => '▀',
                    (true, false) => '▄',
                    (true, true) => ' ',
                };
                out.push(ch);
            }
            if r + 2 < total {
                out.push('\n');
            }
            r += 2;
        }
        out
    }
}

/// Convenience helper: encode `text` and render compact Unicode half-blocks.
pub fn render_qr_unicode(text: &str) -> Option<String> {
    QrCode::encode_bytes(text.as_bytes()).map(|qr| qr.render_unicode())
}

fn char_count_bits(version: u8) -> usize {
    if version <= 9 {
        8
    } else {
        16
    }
}

fn max_byte_capacity(spec: VersionSpec) -> usize {
    let header_bits = 4 + char_count_bits(spec.version);
    let available_bits = spec.total_data_codewords * 8 - header_bits;
    available_bits / 8
}

fn select_version(byte_len: usize) -> Option<VersionSpec> {
    VERSION_SPECS
        .iter()
        .copied()
        .find(|spec| byte_len <= max_byte_capacity(*spec))
}

fn push_bits(bits: &mut Vec<bool>, value: u32, count: usize) {
    for i in (0..count).rev() {
        bits.push(((value >> i) & 1) != 0);
    }
}

fn encode_byte_mode_data(data: &[u8], spec: VersionSpec) -> Vec<u8> {
    let total_bits = spec.total_data_codewords * 8;
    let mut bits = Vec::with_capacity(total_bits);

    // Byte mode indicator: 0100
    push_bits(&mut bits, 0b0100, 4);
    // Character count indicator
    push_bits(&mut bits, data.len() as u32, char_count_bits(spec.version));
    // Data bytes
    for &b in data {
        push_bits(&mut bits, u32::from(b), 8);
    }
    // Terminator (up to 4 zero bits)
    let term = (total_bits - bits.len()).min(4);
    push_bits(&mut bits, 0, term);
    // Pad to byte boundary
    while !bits.len().is_multiple_of(8) {
        bits.push(false);
    }

    let mut codewords = Vec::with_capacity(spec.total_data_codewords);
    for chunk in bits.as_chunks::<8>().0 {
        let mut byte = 0u8;
        for &bit in chunk {
            byte = (byte << 1) | u8::from(bit);
        }
        codewords.push(byte);
    }
    // Pad codewords: alternating 0xEC, 0x11
    let mut toggle = false;
    while codewords.len() < spec.total_data_codewords {
        codewords.push(if toggle { 0x11 } else { 0xEC });
        toggle = !toggle;
    }
    codewords
}

/// Multiplication in GF(256) modulo `x^8 + x^4 + x^3 + x^2 + 1` (`0x11D`).
fn gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut res = 0u8;
    for _ in 0..8 {
        if (b & 1) != 0 {
            res ^= a;
        }
        let hi = (a & 0x80) != 0;
        a <<= 1;
        if hi {
            a ^= 0x1D;
        }
        b >>= 1;
    }
    res
}

/// Build the Reed-Solomon generator polynomial of degree `ec_len` in GF(256),
/// stored with highest-degree coefficient first (`gen[0] == 1`).
fn rs_generator_poly(ec_len: usize) -> Vec<u8> {
    let mut gen = vec![1u8];
    let mut alpha = 1u8;
    for _ in 0..ec_len {
        let mut next = vec![0u8; gen.len() + 1];
        for (i, &coeff) in gen.iter().enumerate() {
            next[i] ^= coeff;
            next[i + 1] ^= gf_mul(coeff, alpha);
        }
        gen = next;
        alpha = gf_mul(alpha, 2);
    }
    gen
}

/// Compute `ec_len` Reed-Solomon error correction codewords for `data`.
fn rs_compute_ec(data: &[u8], ec_len: usize) -> Vec<u8> {
    let gen = rs_generator_poly(ec_len);
    let mut rem = vec![0u8; ec_len];
    for &byte in data {
        let factor = byte ^ rem[0];
        rem.rotate_left(1);
        rem[ec_len - 1] = 0;
        if factor != 0 {
            for j in 0..ec_len {
                rem[j] ^= gf_mul(gen[j + 1], factor);
            }
        }
    }
    rem
}

fn interleave_with_ec(data_codewords: &[u8], spec: VersionSpec) -> Vec<u8> {
    let mut data_blocks: Vec<&[u8]> = Vec::with_capacity(spec.group1_blocks + spec.group2_blocks);
    let mut ec_blocks: Vec<Vec<u8>> = Vec::with_capacity(spec.group1_blocks + spec.group2_blocks);

    let mut offset = 0usize;
    for _ in 0..spec.group1_blocks {
        let block = &data_codewords[offset..offset + spec.group1_data_cw];
        offset += spec.group1_data_cw;
        ec_blocks.push(rs_compute_ec(block, spec.ec_per_block));
        data_blocks.push(block);
    }
    for _ in 0..spec.group2_blocks {
        let block = &data_codewords[offset..offset + spec.group2_data_cw];
        offset += spec.group2_data_cw;
        ec_blocks.push(rs_compute_ec(block, spec.ec_per_block));
        data_blocks.push(block);
    }
    debug_assert_eq!(offset, data_codewords.len());

    let max_data_len = spec.group1_data_cw.max(spec.group2_data_cw);
    let total_len =
        data_codewords.len() + (spec.group1_blocks + spec.group2_blocks) * spec.ec_per_block;
    let mut out = Vec::with_capacity(total_len);

    for i in 0..max_data_len {
        for block in &data_blocks {
            if let Some(&b) = block.get(i) {
                out.push(b);
            }
        }
    }
    for i in 0..spec.ec_per_block {
        for ec in &ec_blocks {
            out.push(ec[i]);
        }
    }
    out
}

fn set_fn_module(
    modules: &mut [bool],
    is_function: &mut [bool],
    size: usize,
    row: usize,
    col: usize,
    dark: bool,
) {
    let idx = row * size + col;
    modules[idx] = dark;
    is_function[idx] = true;
}

fn draw_finder_pattern(
    modules: &mut [bool],
    is_function: &mut [bool],
    size: usize,
    top: usize,
    left: usize,
) {
    for dr in -1isize..=7 {
        for dc in -1isize..=7 {
            let r = top as isize + dr;
            let c = left as isize + dc;
            if r < 0 || c < 0 || r >= size as isize || c >= size as isize {
                continue;
            }
            let dark = if (0..=6).contains(&dr) && (0..=6).contains(&dc) {
                let dist = (dr - 3).abs().max((dc - 3).abs());
                dist != 2
            } else {
                false
            };
            set_fn_module(modules, is_function, size, r as usize, c as usize, dark);
        }
    }
}

fn draw_alignment_pattern(
    modules: &mut [bool],
    is_function: &mut [bool],
    size: usize,
    center_r: usize,
    center_c: usize,
) {
    for dr in -2isize..=2 {
        for dc in -2isize..=2 {
            let r = (center_r as isize + dr) as usize;
            let c = (center_c as isize + dc) as usize;
            let dist = dr.abs().max(dc.abs());
            let dark = dist != 1;
            set_fn_module(modules, is_function, size, r, c, dark);
        }
    }
}

fn build_function_matrix(spec: VersionSpec) -> (Vec<bool>, Vec<bool>) {
    let size = spec.size;
    let mut modules = vec![false; size * size];
    let mut is_function = vec![false; size * size];

    // Timing patterns (row 6 and col 6)
    for i in 0..size {
        let dark = i % 2 == 0;
        set_fn_module(&mut modules, &mut is_function, size, 6, i, dark);
        set_fn_module(&mut modules, &mut is_function, size, i, 6, dark);
    }

    // Three finder patterns + 1-module white separators
    draw_finder_pattern(&mut modules, &mut is_function, size, 0, 0);
    draw_finder_pattern(&mut modules, &mut is_function, size, 0, size - 7);
    draw_finder_pattern(&mut modules, &mut is_function, size, size - 7, 0);

    // Alignment patterns
    let centers = spec.alignment_centers;
    let last = centers.len().saturating_sub(1);
    for (ri, &r) in centers.iter().enumerate() {
        for (ci, &c) in centers.iter().enumerate() {
            if (ri == 0 && ci == 0) || (ri == 0 && ci == last) || (ri == last && ci == 0) {
                continue;
            }
            draw_alignment_pattern(&mut modules, &mut is_function, size, r, c);
        }
    }

    // Reserve format info strips
    for i in 0..=8 {
        if i != 6 {
            set_fn_module(&mut modules, &mut is_function, size, 8, i, false);
            set_fn_module(&mut modules, &mut is_function, size, i, 8, false);
        }
    }
    for i in 0..8 {
        set_fn_module(&mut modules, &mut is_function, size, 8, size - 1 - i, false);
        if i < 7 {
            set_fn_module(&mut modules, &mut is_function, size, size - 1 - i, 8, false);
        }
    }

    // Fixed dark module
    set_fn_module(&mut modules, &mut is_function, size, size - 8, 8, true);

    // Reserve version info blocks (Version 7..=10)
    if spec.version >= 7 {
        for r in 0..6 {
            for c in 0..3 {
                set_fn_module(
                    &mut modules,
                    &mut is_function,
                    size,
                    r,
                    size - 11 + c,
                    false,
                );
                set_fn_module(
                    &mut modules,
                    &mut is_function,
                    size,
                    size - 11 + c,
                    r,
                    false,
                );
            }
        }
    }

    (modules, is_function)
}

fn place_data_bits(modules: &mut [bool], is_function: &[bool], size: usize, codewords: &[u8]) {
    let total_bits = codewords.len() * 8;
    let mut bit_idx = 0usize;
    let mut upward = true;
    let mut col = size as isize - 1;

    while col > 0 {
        if col == 6 {
            col -= 1;
        }
        for step in 0..size {
            let row = if upward { size - 1 - step } else { step };
            for dx in 0..2 {
                let c = (col - dx) as usize;
                let idx = row * size + c;
                if !is_function[idx] {
                    let dark = if bit_idx < total_bits {
                        let byte = codewords[bit_idx / 8];
                        ((byte >> (7 - (bit_idx % 8))) & 1) != 0
                    } else {
                        false
                    };
                    modules[idx] = dark;
                    bit_idx += 1;
                }
            }
        }
        upward = !upward;
        col -= 2;
    }
}

fn mask_condition(mask: u8, r: usize, c: usize) -> bool {
    match mask {
        0 => (r + c).is_multiple_of(2),
        1 => r.is_multiple_of(2),
        2 => c.is_multiple_of(3),
        3 => (r + c).is_multiple_of(3),
        4 => ((r / 2) + (c / 3)).is_multiple_of(2),
        5 => ((r * c) % 2) + ((r * c) % 3) == 0,
        6 => (((r * c) % 2) + ((r * c) % 3)).is_multiple_of(2),
        7 => (((r + c) % 2) + ((r * c) % 3)).is_multiple_of(2),
        _ => false,
    }
}

fn apply_mask(modules: &mut [bool], is_function: &[bool], size: usize, mask: u8) {
    for r in 0..size {
        for c in 0..size {
            let idx = r * size + c;
            if !is_function[idx] && mask_condition(mask, r, c) {
                modules[idx] = !modules[idx];
            }
        }
    }
}

/// Compute the 15-bit ISO 18004 format information word for EC Level L (`0b01`)
/// and mask `0..=7`.
fn format_info_bits(mask: u8) -> u16 {
    let data = (0b01u16 << 3) | u16::from(mask & 0b111);
    let mut rem = data << 10;
    let poly = 0b101_0011_0111u16; // x^10 + x^8 + x^5 + x^4 + x^2 + x + 1
    for i in (10..15).rev() {
        if ((rem >> i) & 1) != 0 {
            rem ^= poly << (i - 10);
        }
    }
    ((data << 10) | rem) ^ 0b101_0100_0001_0010u16
}

fn write_format_info(modules: &mut [bool], size: usize, mask: u8) {
    let bits = format_info_bits(mask);
    let bit = |i: usize| ((bits >> i) & 1) != 0;

    // Copy 1: around top-left finder (bit 14 = MSB at (8,0) .. bit 0 = LSB at (0,8))
    for i in 0..6 {
        modules[8 * size + i] = bit(14 - i);
    }
    modules[8 * size + 7] = bit(8);
    modules[8 * size + 8] = bit(7);
    modules[7 * size + 8] = bit(6);
    for i in 0..6 {
        modules[(5 - i) * size + 8] = bit(5 - i);
    }

    // Copy 2: bottom-left (bits 14..=8) and top-right (bits 7..=0)
    for i in 0..7 {
        modules[(size - 1 - i) * size + 8] = bit(14 - i);
    }
    for i in 0..8 {
        modules[8 * size + (size - 8 + i)] = bit(7 - i);
    }
}

/// Compute the 18-bit ISO 18004 version information word for versions 7..=40.
fn version_info_bits(version: u8) -> u32 {
    let data = u32::from(version);
    let mut rem = data << 12;
    let poly = 0b1_1111_0010_0101u32;
    for i in (12..18).rev() {
        if ((rem >> i) & 1) != 0 {
            rem ^= poly << (i - 12);
        }
    }
    (data << 12) | rem
}

fn write_version_info(modules: &mut [bool], size: usize, version: u8) {
    let bits = version_info_bits(version);
    for k in 0..18 {
        let dark = ((bits >> k) & 1) != 0;
        let a = k / 3;
        let b = size - 11 + (k % 3);
        modules[a * size + b] = dark;
        modules[b * size + a] = dark;
    }
}

fn penalty_score(modules: &[bool], size: usize) -> u32 {
    let mut score = 0u32;
    let at = |r: usize, c: usize| modules[r * size + c];

    // Rule 1: runs of 5+ same-colored modules in rows and columns
    for r in 0..size {
        let mut run_color = at(r, 0);
        let mut run_len = 1u32;
        for c in 1..size {
            let color = at(r, c);
            if color == run_color {
                run_len += 1;
                if run_len == 5 {
                    score += 3;
                } else if run_len > 5 {
                    score += 1;
                }
            } else {
                run_color = color;
                run_len = 1;
            }
        }
    }
    for c in 0..size {
        let mut run_color = at(0, c);
        let mut run_len = 1u32;
        for r in 1..size {
            let color = at(r, c);
            if color == run_color {
                run_len += 1;
                if run_len == 5 {
                    score += 3;
                } else if run_len > 5 {
                    score += 1;
                }
            } else {
                run_color = color;
                run_len = 1;
            }
        }
    }

    // Rule 2: 2x2 blocks of same color
    for r in 0..size - 1 {
        for c in 0..size - 1 {
            let v = at(r, c);
            if v == at(r, c + 1) && v == at(r + 1, c) && v == at(r + 1, c + 1) {
                score += 3;
            }
        }
    }

    // Rule 3: finder-like 1:1:3:1:1 patterns with 4-module light margin
    const PAT_A: [bool; 11] = [
        true, false, true, true, true, false, true, false, false, false, false,
    ];
    const PAT_B: [bool; 11] = [
        false, false, false, false, true, false, true, true, true, false, true,
    ];
    for r in 0..size {
        for c in 0..=size - 11 {
            let mut match_a = true;
            let mut match_b = true;
            for k in 0..11 {
                let v = at(r, c + k);
                if v != PAT_A[k] {
                    match_a = false;
                }
                if v != PAT_B[k] {
                    match_b = false;
                }
            }
            if match_a || match_b {
                score += 40;
            }
        }
    }
    for c in 0..size {
        for r in 0..=size - 11 {
            let mut match_a = true;
            let mut match_b = true;
            for k in 0..11 {
                let v = at(r + k, c);
                if v != PAT_A[k] {
                    match_a = false;
                }
                if v != PAT_B[k] {
                    match_b = false;
                }
            }
            if match_a || match_b {
                score += 40;
            }
        }
    }

    // Rule 4: dark/light balance
    let dark_count = modules.iter().filter(|&&m| m).count();
    let total = size * size;
    let pct = (dark_count * 100) / total;
    let k = pct.abs_diff(50) / 5;
    score += (k as u32) * 10;

    score
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gf256_multiplication_and_rs_ec_match_iso_18004_vectors() {
        assert_eq!(gf_mul(0, 0x53), 0);
        assert_eq!(gf_mul(1, 0x53), 0x53);
        assert_eq!(gf_mul(2, 0x8E), 0x01); // 2 * 0x8E = 0x11C = 1 (mod 0x11D)
        assert_eq!(gf_mul(2, 0x80), 0x1D);

        // ISO 18004 Version 1-M example data block (16 bytes -> 10 EC bytes)
        // Standard well-known vector for "HELLO WORLD" (Version 1-Q, 13 data -> 13 EC):
        // Also verify Version 1-L generator poly degree 7:
        let gen7 = rs_generator_poly(7);
        assert_eq!(gen7.len(), 8);
        assert_eq!(gen7[0], 1);
        // ISO 18004 Annex A degree-7 generator polynomial coefficients:
        // x^7 + 127x^6 + 122x^5 + 154x^4 + 164x^3 + 11x^2 + 68x + 117
        assert_eq!(gen7, vec![1, 127, 122, 154, 164, 11, 68, 117]);

        // Verify RS remainder property: appending EC to data yields zero syndrome
        // at all roots alpha^0 .. alpha^(ec_len-1).
        let msg = b"https://morpheus.ts.net/?token=0123456789abcdef";
        let ec = rs_compute_ec(msg, 15);
        assert_eq!(ec.len(), 15);
        let mut codeword = msg.to_vec();
        codeword.extend_from_slice(&ec);
        let mut alpha = 1u8;
        for _ in 0..15 {
            let mut eval = 0u8;
            for &c in &codeword {
                eval = gf_mul(eval, alpha) ^ c;
            }
            assert_eq!(eval, 0, "RS codeword must vanish at generator root {alpha}");
            alpha = gf_mul(alpha, 2);
        }
    }

    #[test]
    fn format_and_version_info_match_iso_18004_tables() {
        // ISO 18004 Table C.1: EC Level L (01), mask 0..=7
        let expected_format = [
            0x77C4u16, 0x72F3, 0x7DAA, 0x789D, 0x662F, 0x6318, 0x6C41, 0x6976,
        ];
        for (mask, &expected) in expected_format.iter().enumerate() {
            assert_eq!(
                format_info_bits(mask as u8),
                expected,
                "format info mismatch for L mask {mask}"
            );
        }

        // ISO 18004 Table D.1: Version 7..=10
        assert_eq!(version_info_bits(7), 0x07C94);
        assert_eq!(version_info_bits(8), 0x085BC);
        assert_eq!(version_info_bits(9), 0x09A99);
        assert_eq!(version_info_bits(10), 0x0A4D3);
    }

    #[test]
    fn version_selection_covers_v1_through_v10_and_rejects_oversized() {
        let v1 = QrCode::encode_bytes(b"http://10.0.0.1:1").expect("v1");
        assert_eq!(v1.version(), 1);
        assert_eq!(v1.size(), 21);

        let v2 = QrCode::encode_bytes(&[b'a'; 18]).expect("v2");
        assert_eq!(v2.version(), 2);
        assert_eq!(v2.size(), 25);

        // Typical Tailscale HTTPS pairing URL (~95 bytes) -> Version 5
        let url = "https://devbox.tail12345.ts.net/?token=0123456789abcdef0123456789abcdef0123456789abcdef";
        let qr_url = QrCode::encode_bytes(url.as_bytes()).expect("tailscale url");
        assert_eq!(qr_url.version(), 5);
        assert_eq!(qr_url.size(), 37);

        // Version 10 max Byte-mode capacity = 271 bytes (uses 16-bit char count + 2 groups)
        let v10 = QrCode::encode_bytes(&[b'x'; 271]).expect("v10 max");
        assert_eq!(v10.version(), 10);
        assert_eq!(v10.size(), 57);

        // 272 bytes exceeds Version 10 EC-L capacity
        assert!(QrCode::encode_bytes(&[b'x'; 272]).is_none());
    }

    #[test]
    fn finder_timing_alignment_and_dark_module_patterns_are_exact() {
        let qr = QrCode::encode_bytes(&[b'M'; 160]).expect("v8");
        assert_eq!(qr.version(), 8);
        let size = qr.size();
        assert_eq!(size, 49);

        // Verify all 3 finder patterns (7x7 outer ring dark, 5x5 ring light, 3x3 center dark)
        for (top, left) in [(0, 0), (0, size - 7), (size - 7, 0)] {
            for dr in 0..7 {
                for dc in 0..7 {
                    let dist = (dr as isize - 3).abs().max((dc as isize - 3).abs());
                    let expected = dist != 2;
                    assert_eq!(
                        qr.is_dark(top + dr, left + dc),
                        expected,
                        "finder mismatch at ({}, {})",
                        top + dr,
                        left + dc
                    );
                }
            }
        }

        // Verify timing patterns between separators (row 6 and col 6, indices 8..size-8)
        for i in 8..size - 8 {
            let expected = i % 2 == 0;
            assert_eq!(qr.is_dark(6, i), expected, "horizontal timing at {i}");
            assert_eq!(qr.is_dark(i, 6), expected, "vertical timing at {i}");
        }

        // Verify fixed dark module at (size - 8, 8)
        assert!(qr.is_dark(size - 8, 8), "dark module must be set");

        // Verify an alignment pattern center for V8: (24, 24) and (42, 42)
        for (cr, cc) in [(24usize, 24usize), (42, 42)] {
            for dr in -2isize..=2 {
                for dc in -2isize..=2 {
                    let dist = dr.abs().max(dc.abs());
                    let expected = dist != 1;
                    assert_eq!(
                        qr.is_dark((cr as isize + dr) as usize, (cc as isize + dc) as usize),
                        expected,
                        "alignment mismatch near ({cr}, {cc})"
                    );
                }
            }
        }
    }

    #[test]
    fn unicode_half_block_rendering_uses_only_valid_blocks_and_quiet_zone() {
        let url = "https://morpheus.ts.net/?token=abc123";
        let qr = QrCode::encode_bytes(url.as_bytes()).expect("qr encode");
        let rendered = qr.render_unicode();
        assert_eq!(rendered, render_qr_unicode(url).expect("qr helper"));
        let lines: Vec<&str> = rendered.lines().collect();
        let expected_total = qr.size() + 8; // 4-module quiet zone on each side
        assert_eq!(lines.len(), expected_total.div_ceil(2));

        let width = lines[0].chars().count();
        assert_eq!(width, expected_total);
        for line in &lines {
            let chars: Vec<char> = line.chars().collect();
            assert_eq!(chars.len(), width, "every row must have equal width");
            for &ch in &chars {
                assert!(
                    matches!(ch, '█' | '▀' | '▄' | ' '),
                    "unexpected QR character: {ch:?}"
                );
            }
            // Left and right 4-module quiet zones on every row
            assert!(
                chars[..4].iter().all(|&c| c == '█'),
                "left 4X quiet zone must be solid light blocks"
            );
            assert!(
                chars[width - 4..].iter().all(|&c| c == '█'),
                "right 4X quiet zone must be solid light blocks"
            );
        }
        // Top 4 module rows (2 half-block lines) must be solid light blocks
        assert!(
            lines[0].chars().all(|c| c == '█') && lines[1].chars().all(|c| c == '█'),
            "top 4X quiet zone must be solid light blocks"
        );
        // Bottom 4 module rows: last 2 half-block lines cover rows total-3..total (3 modules + padding)
        // and the preceding line's bottom half covers row total-4 (4th bottom quiet module).
        let n = lines.len();
        assert!(
            lines[n - 1].chars().all(|c| c == '█') && lines[n - 2].chars().all(|c| c == '█'),
            "bottom 4X quiet zone rows must be solid light blocks"
        );
        assert!(
            lines[n - 3].chars().all(|c| matches!(c, '█' | '▄')),
            "first bottom quiet zone row (bottom half of line n-3) must be all light"
        );
    }
}
