//! 8-fold dihedral symmetry (`D4`) for 15x15 Gomoku boards, canonical 128-bit
//! Zobrist hashing, coordinate formatting, and the 35 unique White move-2 orbits
//! after Black opens at center H8 (`(7, 7)`).

use std::sync::LazyLock;

use crate::constants::{BOARD_AREA, BOARD_SIZE};
use crate::fast_engine::board::FastBoard;
use crate::fast_engine::pattern::{FE_BLACK, FE_WHITE};

/// Fast zero-dependency non-cryptographic hasher specialized for already-mixed
/// 128-bit Zobrist keys (`u128`), eliminating `SipHash` overhead in hot solver TTs.
#[derive(Default)]
pub struct ZobristHasher(u64);

impl std::hash::Hasher for ZobristHasher {
    #[inline(always)]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline(always)]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0 ^ b as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        }
    }

    #[inline(always)]
    fn write_u128(&mut self, i: u128) {
        let lo = i as u64;
        let hi = (i >> 64) as u64;
        self.0 = lo ^ hi.rotate_left(17);
    }

    #[inline(always)]
    fn write_u64(&mut self, i: u64) {
        self.0 ^= i;
    }
}

pub type FastBuildHasher = std::hash::BuildHasherDefault<ZobristHasher>;
pub type FastHashMap<K, V> = std::collections::HashMap<K, V, FastBuildHasher>;
pub type FastHashSet<K> = std::collections::HashSet<K, FastBuildHasher>;

/// Center square `(7, 7)` = `112` = `H8`.
pub const CENTER_POS: usize = 7 * BOARD_SIZE + 7;

/// Number of symmetries in the dihedral group `D4`.
pub const SYM_COUNT: usize = 8;

/// Inverse symmetry index for each `sym in 0..8`.
pub const INV_SYM: [usize; SYM_COUNT] = [0, 3, 2, 1, 4, 5, 6, 7];

const fn build_sym_table() -> [[u8; BOARD_AREA]; SYM_COUNT] {
    let mut table = [[0_u8; BOARD_AREA]; SYM_COUNT];
    let mut sym = 0_usize;
    while sym < SYM_COUNT {
        let mut pos = 0_usize;
        while pos < BOARD_AREA {
            let x = pos % BOARD_SIZE;
            let y = pos / BOARD_SIZE;
            let (nx, ny) = match sym {
                0 => (x, y),
                1 => (BOARD_SIZE - 1 - y, x),
                2 => (BOARD_SIZE - 1 - x, BOARD_SIZE - 1 - y),
                3 => (y, BOARD_SIZE - 1 - x),
                4 => (BOARD_SIZE - 1 - x, y),
                5 => (y, x),
                6 => (x, BOARD_SIZE - 1 - y),
                _ => (BOARD_SIZE - 1 - y, BOARD_SIZE - 1 - x),
            };
            table[sym][pos] = (ny * BOARD_SIZE + nx) as u8;
            pos += 1;
        }
        sym += 1;
    }
    table
}

static SYM_TABLE: [[u8; BOARD_AREA]; SYM_COUNT] = build_sym_table();

/// Apply dihedral symmetry `sym in 0..8` to board square `pos in 0..225`.
#[inline(always)]
pub fn transform_pos(pos: usize, sym: usize) -> usize {
    debug_assert!(pos < BOARD_AREA && sym < SYM_COUNT);
    SYM_TABLE[sym][pos] as usize
}

/// Apply the inverse of `sym` to `pos`.
#[inline(always)]
pub fn inverse_transform_pos(pos: usize, sym: usize) -> usize {
    transform_pos(pos, INV_SYM[sym])
}

/// 128-bit Zobrist table (two independent 64-bit hashes) for near-zero
/// collision canonical position keys.
struct Zobrist128 {
    piece: [[u128; BOARD_AREA]; 2],
    side_to_move: u128,
    initial: u128,
}

static ZOBRIST128: LazyLock<Zobrist128> = LazyLock::new(|| {
    let mut state = 0xD1B5_4A32_D192_ED03_u64;
    let mut next_u64 = || {
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    };
    let mut next_u128 = || {
        let lo = next_u64() as u128;
        let hi = next_u64() as u128;
        (hi << 64) | lo
    };

    let mut piece = [[0_u128; BOARD_AREA]; 2];
    for side in 0..2 {
        for pos in 0..BOARD_AREA {
            piece[side][pos] = next_u128();
        }
    }
    let side_to_move = next_u128();
    let initial = next_u128();
    Zobrist128 {
        piece,
        side_to_move,
        initial,
    }
});

/// Incrementally maintains all 8 dihedral 128-bit Zobrist hashes in O(8) XORs
/// per move/undo, allowing O(1) canonical key queries without scanning the board.
#[derive(Clone, Copy, Debug)]
pub struct SymHashTracker {
    hashes: [u128; SYM_COUNT],
}

impl SymHashTracker {
    pub fn new() -> Self {
        let init = ZOBRIST128.initial;
        Self {
            hashes: [init; SYM_COUNT],
        }
    }

    pub fn from_board(board: &FastBoard) -> Self {
        let mut tracker = Self::new();
        for pos in 0..BOARD_AREA {
            match board.cell_bits(pos) {
                0b10 => tracker.xor_stone(FE_BLACK, pos),
                0b01 => tracker.xor_stone(FE_WHITE, pos),
                _ => {}
            }
        }
        if board.side_to_move() == FE_WHITE {
            tracker.xor_side();
        }
        tracker
    }

    #[inline(always)]
    pub fn xor_stone(&mut self, side: usize, pos: usize) {
        let z = &*ZOBRIST128;
        for sym in 0..SYM_COUNT {
            let tpos = transform_pos(pos, sym);
            self.hashes[sym] ^= z.piece[side][tpos];
        }
    }

    #[inline(always)]
    pub fn xor_side(&mut self) {
        let s = ZOBRIST128.side_to_move;
        for h in &mut self.hashes {
            *h ^= s;
        }
    }

    #[inline(always)]
    pub fn play(&mut self, side: usize, pos: usize) {
        let z = &*ZOBRIST128;
        let stm = z.side_to_move;
        for sym in 0..SYM_COUNT {
            let tpos = transform_pos(pos, sym);
            self.hashes[sym] ^= z.piece[side][tpos] ^ stm;
        }
    }

    #[inline(always)]
    pub fn undo(&mut self, side: usize, pos: usize) {
        self.play(side, pos);
    }

    #[inline(always)]
    pub fn play_pass(&mut self) {
        self.xor_side();
    }

    #[inline(always)]
    pub fn undo_pass(&mut self) {
        self.xor_side();
    }

    /// Returns `(canonical_key, sym)` where `sym` maps the current board to
    /// its canonical orientation achieving the minimum 128-bit hash.
    #[inline(always)]
    pub fn canonical(&self) -> (u128, usize) {
        let mut best_hash = self.hashes[0];
        let mut best_sym = 0_usize;
        for sym in 1..SYM_COUNT {
            let h = self.hashes[sym];
            if h < best_hash {
                best_hash = h;
                best_sym = sym;
            }
        }
        (best_hash, best_sym)
    }

    /// Raw orientation-0 hash (useful when symmetry folding is not desired).
    #[inline(always)]
    pub fn raw_hash(&self) -> u128 {
        self.hashes[0]
    }
}

impl Default for SymHashTracker {
    fn default() -> Self {
        Self::new()
    }
}

/// Compute `(canonical_key, sym)` directly from a `FastBoard`.
pub fn canonical_key_from_board(board: &FastBoard) -> (u128, usize) {
    SymHashTracker::from_board(board).canonical()
}

/// Enumerate the 35 symmetry-inequivalent White move-2 squares after Black plays
/// center `H8 = (7, 7)`.
///
/// Ordered by Chebyshev distance from center (closest/hardest first or can be
/// reversed by caller), breaking ties by `(dx, dy)` in the canonical octant
/// `7 <= x <= 14, 7 <= y <= x`.
pub fn unique_white_move2_orbits() -> Vec<usize> {
    let mut coords = Vec::with_capacity(35);
    for dx in 1..=7_usize {
        for dy in 0..=dx {
            let x = 7 + dx;
            let y = 7 + dy;
            coords.push(y * BOARD_SIZE + x);
        }
    }
    debug_assert_eq!(coords.len(), 35);
    coords
}

/// Format a square `pos = y * 15 + x` as algebraic coordinate `A1..O15`
/// (`x = 0..14 -> 'A'..'O'`, `y = 0..14 -> 1..15`, so `(7, 7) -> "H8"`).
pub fn format_coord(pos: usize) -> String {
    let x = pos % BOARD_SIZE;
    let y = pos / BOARD_SIZE;
    let col = (b'A' + x as u8) as char;
    format!("{col}{}", y + 1)
}

/// Parse algebraic (`H8`, `i9`) or `x,y` (`7,8`) coordinate into `pos = y * 15 + x`.
pub fn parse_coord(s: &str) -> Result<usize, String> {
    let trimmed = s.trim();
    if let Some((xs, ys)) = trimmed.split_once(',') {
        let x: usize = xs
            .trim()
            .parse()
            .map_err(|_| format!("invalid x coordinate in '{s}'"))?;
        let y: usize = ys
            .trim()
            .parse()
            .map_err(|_| format!("invalid y coordinate in '{s}'"))?;
        if x < BOARD_SIZE && y < BOARD_SIZE {
            return Ok(y * BOARD_SIZE + x);
        }
        return Err(format!("coordinate out of range: '{s}'"));
    }

    let bytes = trimmed.as_bytes();
    if bytes.len() < 2 || bytes.len() > 3 {
        return Err(format!("invalid coordinate '{s}'"));
    }
    let col_ch = (bytes[0] as char).to_ascii_uppercase();
    if !('A'..='O').contains(&col_ch) {
        return Err(format!("invalid column in '{s}'"));
    }
    let x = (col_ch as u8 - b'A') as usize;
    let row_str = &trimmed[1..];
    let row_1based: usize = row_str
        .parse()
        .map_err(|_| format!("invalid row in '{s}'"))?;
    if !(1..=BOARD_SIZE).contains(&row_1based) {
        return Err(format!("row out of range in '{s}'"));
    }
    let y = row_1based - 1;
    Ok(y * BOARD_SIZE + x)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fast_engine::board::CandRange;
    use crate::rules::RuleSet;
    use std::collections::HashSet;

    #[test]
    fn dihedral_inverse_is_exact_for_all_squares() {
        for sym in 0..SYM_COUNT {
            for pos in 0..BOARD_AREA {
                let t = transform_pos(pos, sym);
                assert_eq!(inverse_transform_pos(t, sym), pos);
            }
            // Center is fixed under all 8 symmetries.
            assert_eq!(transform_pos(CENTER_POS, sym), CENTER_POS);
        }
    }

    #[test]
    fn unique_white_move2_covers_all_224_empty_cells() {
        let orbits = unique_white_move2_orbits();
        assert_eq!(orbits.len(), 35);
        let mut covered = HashSet::new();
        for &p in &orbits {
            assert_ne!(p, CENTER_POS);
            for sym in 0..SYM_COUNT {
                covered.insert(transform_pos(p, sym));
            }
        }
        assert_eq!(covered.len(), BOARD_AREA - 1);
        assert!(!covered.contains(&CENTER_POS));
    }

    #[test]
    fn sym_hash_tracker_matches_board_and_folds_symmetries() {
        let mut b1 = FastBoard::new(RuleSet::Freestyle, CandRange::Square3Line4);
        let mut t1 = SymHashTracker::new();
        let moves = [
            CENTER_POS,
            parse_coord("I8").unwrap(),
            parse_coord("J10").unwrap(),
        ];
        for &m in &moves {
            let side = b1.side_to_move();
            b1.play(m);
            t1.play(side, m);
        }
        assert_eq!(t1.canonical(), canonical_key_from_board(&b1));

        // Rotate/reflect the entire sequence under every symmetry; canonical key must match.
        for sym in 0..SYM_COUNT {
            let mut b2 = FastBoard::new(RuleSet::Freestyle, CandRange::Square3Line4);
            let mut t2 = SymHashTracker::new();
            for &m in &moves {
                let side = b2.side_to_move();
                let tm = transform_pos(m, sym);
                b2.play(tm);
                t2.play(side, tm);
            }
            assert_eq!(t1.canonical().0, t2.canonical().0, "mismatch for sym {sym}");
        }
    }

    #[test]
    fn coord_roundtrip() {
        assert_eq!(parse_coord("H8").unwrap(), CENTER_POS);
        assert_eq!(format_coord(CENTER_POS), "H8");
        assert_eq!(parse_coord("I9").unwrap(), 8 * BOARD_SIZE + 8);
        assert_eq!(parse_coord("7,8").unwrap(), 8 * BOARD_SIZE + 7);
        assert_eq!(format_coord(8 * BOARD_SIZE + 7), "H9");
    }
}
