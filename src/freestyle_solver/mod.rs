//! Offline 15x15 Freestyle Black-first-win solver, compact winning strategy
//! book, and independent full-board mathematical verifier.
//!
//! Completely isolated from the main NNUE alpha-beta engine (`fast_engine`) and
//! classical engine (`search`), reusing only `FastBoard`, `movegen`, and
//! `Mix9svqEvaluator` (for Black OR-node policy guidance during offline proving).

pub mod dfpn;
pub mod symmetry;
pub mod vct;

use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

use crate::constants::BOARD_AREA;
use crate::fast_engine::board::FastBoard;
use crate::fast_engine::movegen::find_p4_pos;
use crate::fast_engine::pattern::{Pattern4, FE_BLACK, FE_WHITE};
use crate::freestyle_solver::symmetry::{
    canonical_key_from_board, inverse_transform_pos, transform_pos, FastBuildHasher, FastHashMap,
    CENTER_POS,
};
use crate::freestyle_solver::vct::{VctConfig, VctSolver};
use crate::rules::RuleSet;

const BOOK_MAGIC: &[u8; 8] = b"RGFWBOOK";
const BOOK_VERSION_V1: u32 = 1;
const BOOK_VERSION_V2: u32 = 2;

#[inline]
pub fn fold_key128_to_64(k: u128) -> u64 {
    (k as u64) ^ ((k >> 64) as u64)
}

/// Resolve the default Freestyle Black-win book path from an explicit path,
/// `RUST_GOMOKU_FREESTYLE_BOOK`, or standard relative locations.
pub fn resolve_default_freestyle_book_path(explicit: Option<&str>) -> Option<PathBuf> {
    if let Some(raw) = explicit.filter(|s| !s.trim().is_empty()) {
        let p = PathBuf::from(raw);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(env_val) = std::env::var("RUST_GOMOKU_FREESTYLE_BOOK") {
        let trimmed = env_val.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    let rel_candidates = [
        "freestyle_black_win.book",
        "data/freestyle_black_win.book",
        "opponent/freestyle-book/freestyle_black_win.book",
    ];
    for rel in &rel_candidates {
        let p = PathBuf::from(rel);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            for rel in &rel_candidates {
                let p = dir.join(rel);
                if p.is_file() {
                    return Some(p);
                }
            }
        }
    }
    None
}

/// Compact winning strategy book mapping canonical Black-to-move position keys
/// to a canonical winning Black move (`0..225`).
///
/// Supports two binary formats:
/// - **v1** (17 bytes/entry, `u128` key LE + `u8` move): used during offline proving/merging.
/// - **v2** (~7.1 bytes/entry, sorted `u64` delta-LEB128 + `u8` move): compact runtime format
///   with verified zero hash collisions and ~10.5 MB in-memory sorted-vector footprint.
#[derive(Clone, Debug, Default)]
pub struct WinningBook {
    pub vct_max_depth: u16,
    entries: FastHashMap<u128, u8>,
    compact_keys: Vec<u64>,
    compact_moves: Vec<u8>,
}

impl WinningBook {
    pub fn new(vct_max_depth: u16) -> Self {
        Self {
            vct_max_depth,
            entries: FastHashMap::default(),
            compact_keys: Vec::new(),
            compact_moves: Vec::new(),
        }
    }

    pub fn len(&self) -> usize {
        if !self.compact_keys.is_empty() {
            self.compact_keys.len()
        } else {
            self.entries.len()
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn is_compact_v2(&self) -> bool {
        !self.compact_keys.is_empty()
    }

    /// Return `true` when the book contains at least one entry AND has a legal
    /// opening move from the empty 15x15 Freestyle board.
    pub fn is_usable_from_empty_board(&self) -> bool {
        if self.is_empty() {
            return false;
        }
        let empty = FastBoard::new(
            RuleSet::Freestyle,
            crate::fast_engine::board::CandRange::Square3Line4,
        );
        matches!(self.lookup_board(&empty), Some(mv) if mv < BOARD_AREA && empty.is_empty(mv))
    }

    /// Insert a Black move for a board given its `(canonical_key, sym)`.
    pub fn insert_oriented(&mut self, canon_key: u128, sym: usize, actual_move: usize) {
        debug_assert!(actual_move < BOARD_AREA);
        let canon_mv = transform_pos(actual_move, sym) as u8;
        self.insert_canonical(canon_key, canon_mv);
    }

    /// Insert an already-canonical `(key, move)` pair.
    pub fn insert_canonical(&mut self, canon_key: u128, canon_move: u8) {
        debug_assert!((canon_move as usize) < BOARD_AREA);
        if self.is_compact_v2() {
            let k64 = fold_key128_to_64(canon_key);
            match self.compact_keys.binary_search(&k64) {
                Ok(idx) => {
                    self.compact_moves[idx] = canon_move;
                }
                Err(idx) => {
                    self.compact_keys.insert(idx, k64);
                    self.compact_moves.insert(idx, canon_move);
                }
            }
        } else {
            self.entries.insert(canon_key, canon_move);
        }
    }

    /// Lookup a winning Black move given `(canonical_key, sym)`, returning the
    /// move mapped back into the caller's board orientation.
    #[inline]
    pub fn lookup_oriented(&self, canon_key: u128, sym: usize) -> Option<usize> {
        let canon_mv = if !self.compact_keys.is_empty() {
            let k64 = fold_key128_to_64(canon_key);
            let idx = self.compact_keys.binary_search(&k64).ok()?;
            self.compact_moves[idx]
        } else {
            *self.entries.get(&canon_key)?
        };
        Some(inverse_transform_pos(canon_mv as usize, sym))
    }

    /// Lookup directly from a `FastBoard`.
    pub fn lookup_board(&self, board: &FastBoard) -> Option<usize> {
        let (key, sym) = canonical_key_from_board(board);
        self.lookup_oriented(key, sym)
    }

    /// Insert the empty-board opening move (`H8` center) so a merged full-board
    /// book can be queried and verified directly from an empty 15x15 board.
    pub fn insert_empty_board_center(&mut self) {
        let empty = FastBoard::new(
            RuleSet::Freestyle,
            crate::fast_engine::board::CandRange::Square3Line4,
        );
        let (key, sym) = canonical_key_from_board(&empty);
        self.insert_oriented(key, sym, CENTER_POS);
    }

    /// O(1) lookup for immediate tactical wins (`AFive`, unobstructed `BFlex4`)
    /// and symmetry-folded `WinningBook` hits without running VCT.
    pub fn lookup_immediate_or_book_move(&self, board: &FastBoard) -> Option<usize> {
        debug_assert_eq!(board.rule(), RuleSet::Freestyle);
        debug_assert_eq!(board.side_to_move(), FE_BLACK);

        if board.p4_count(FE_BLACK, Pattern4::AFive) > 0 {
            let pos = find_p4_pos(board, FE_BLACK, Pattern4::AFive) as usize;
            if pos < BOARD_AREA && board.is_empty(pos) {
                return Some(pos);
            }
        }
        if board.p4_count(FE_WHITE, Pattern4::AFive) == 0
            && board.p4_count(FE_BLACK, Pattern4::BFlex4) > 0
        {
            let pos = find_p4_pos(board, FE_BLACK, Pattern4::BFlex4) as usize;
            if pos < BOARD_AREA && board.is_empty(pos) {
                return Some(pos);
            }
        }
        if let Some(mv) = self.lookup_board(board) {
            if mv < BOARD_AREA && board.is_empty(mv) {
                return Some(mv);
            }
        }
        None
    }

    /// Runtime move selector for the 100% Black-win Freestyle mode with optional
    /// VCT node budget (`0` = unlimited) and optional wall-clock deadline.
    pub fn choose_winning_move_with_budget(
        &self,
        board: &mut FastBoard,
        vct: &mut VctSolver,
        vct_node_limit: u64,
        deadline: Option<std::time::Instant>,
    ) -> Option<usize> {
        if let Some(mv) = self.lookup_immediate_or_book_move(board) {
            return Some(mv);
        }
        if vct_node_limit == 1 || deadline.is_some_and(|d| std::time::Instant::now() >= d) {
            return None;
        }
        let cfg = VctConfig {
            max_threats: self.vct_max_depth as u8,
            max_attack_moves: 18,
            node_limit: vct_node_limit,
        };
        vct.set_deadline(deadline);
        let outcome = vct.solve_vct(board, cfg, false);
        vct.set_deadline(None);
        outcome.winning_move
    }

    /// Runtime move selector for the 100% Black-win Freestyle mode:
    /// 1. Immediate five-in-a-row (`AFive`),
    /// 2. Immediate open-four (`BFlex4`, when White has no `AFive`),
    /// 3. O(1) symmetry-folded `WinningBook` lookup,
    /// 4. Deterministic real-time Freestyle VCT solver (matching the Verifier).
    pub fn choose_winning_move(
        &self,
        board: &mut FastBoard,
        vct: &mut VctSolver,
        vct_node_limit: u64,
    ) -> Option<usize> {
        self.choose_winning_move_with_budget(board, vct, vct_node_limit, None)
    }

    fn sorted_compact_pairs(&self) -> Vec<(u64, u8)> {
        if self.is_compact_v2() {
            self.compact_keys
                .iter()
                .copied()
                .zip(self.compact_moves.iter().copied())
                .collect()
        } else {
            let mut pairs: Vec<(u64, u8)> = self
                .entries
                .iter()
                .map(|(&k, &v)| (fold_key128_to_64(k), v))
                .collect();
            pairs.sort_unstable_by_key(|&(k, _)| k);
            pairs.dedup_by_key(|p| p.0);
            pairs
        }
    }

    /// Merge another book into `self` (preserving existing entries on key overlap).
    ///
    /// If either `self` or `other` uses the compact v2 64-bit representation,
    /// `self` is upgraded in-place to compact v2 so v2 entries are never dropped.
    pub fn merge_from(&mut self, other: &WinningBook) {
        self.vct_max_depth = self.vct_max_depth.max(other.vct_max_depth);
        if !self.is_compact_v2() && !other.is_compact_v2() {
            for (&k, &v) in &other.entries {
                self.entries.entry(k).or_insert(v);
            }
            return;
        }
        if !self.is_compact_v2() {
            let pairs = self.sorted_compact_pairs();
            self.entries.clear();
            self.compact_keys = pairs.iter().map(|&(k, _)| k).collect();
            self.compact_moves = pairs.iter().map(|&(_, mv)| mv).collect();
        }
        let other_pairs = other.sorted_compact_pairs();
        let mut merged_keys = Vec::with_capacity(self.compact_keys.len() + other_pairs.len());
        let mut merged_moves = Vec::with_capacity(self.compact_keys.len() + other_pairs.len());
        let (mut i, mut j) = (0_usize, 0_usize);
        while i < self.compact_keys.len() && j < other_pairs.len() {
            let ak = self.compact_keys[i];
            let (bk, bm) = other_pairs[j];
            if ak < bk {
                merged_keys.push(ak);
                merged_moves.push(self.compact_moves[i]);
                i += 1;
            } else if bk < ak {
                merged_keys.push(bk);
                merged_moves.push(bm);
                j += 1;
            } else {
                merged_keys.push(ak);
                merged_moves.push(self.compact_moves[i]);
                i += 1;
                j += 1;
            }
        }
        while i < self.compact_keys.len() {
            merged_keys.push(self.compact_keys[i]);
            merged_moves.push(self.compact_moves[i]);
            i += 1;
        }
        while j < other_pairs.len() {
            merged_keys.push(other_pairs[j].0);
            merged_moves.push(other_pairs[j].1);
            j += 1;
        }
        self.compact_keys = merged_keys;
        self.compact_moves = merged_moves;
    }

    pub fn save_to_file(&self, path: &Path) -> io::Result<()> {
        if self.is_compact_v2() {
            return self.save_compact_v2(path);
        }
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let file = File::create(path)?;
        let mut w = BufWriter::new(file);
        w.write_all(BOOK_MAGIC)?;
        w.write_all(&BOOK_VERSION_V1.to_le_bytes())?;
        w.write_all(&self.vct_max_depth.to_le_bytes())?;
        w.write_all(&0_u16.to_le_bytes())?;

        let mut sorted: Vec<(u128, u8)> = self.entries.iter().map(|(&k, &v)| (k, v)).collect();
        sorted.sort_unstable_by_key(|&(k, _)| k);

        w.write_all(&(sorted.len() as u64).to_le_bytes())?;
        for (k, v) in sorted {
            w.write_all(&k.to_le_bytes())?;
            w.write_all(&[v])?;
        }
        w.flush()
    }

    /// Export a compact v2 binary book (~7.1 bytes/entry on disk, ~9 bytes/entry in RAM).
    ///
    /// Folds 128-bit canonical Zobrist keys to 64-bit, strictly verifies **zero collisions**
    /// across all entries, sorts by `u64` key, and writes LEB128-varint key deltas + 1-byte moves.
    pub fn save_compact_v2(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let mut pairs: Vec<(u64, u8)> = if !self.compact_keys.is_empty() {
            self.compact_keys
                .iter()
                .copied()
                .zip(self.compact_moves.iter().copied())
                .collect()
        } else {
            self.entries
                .iter()
                .map(|(&k, &v)| (fold_key128_to_64(k), v))
                .collect()
        };
        pairs.sort_unstable_by_key(|&(k, _)| k);
        for win in pairs.windows(2) {
            if win[0].0 == win[1].0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "64-bit key collision detected during v2 compression: {:#x}",
                        win[0].0
                    ),
                ));
            }
        }

        let file = File::create(path)?;
        let mut w = BufWriter::new(file);
        w.write_all(BOOK_MAGIC)?;
        w.write_all(&BOOK_VERSION_V2.to_le_bytes())?;
        w.write_all(&self.vct_max_depth.to_le_bytes())?;
        w.write_all(&0_u16.to_le_bytes())?;
        w.write_all(&(pairs.len() as u64).to_le_bytes())?;

        let mut prev: u64 = 0;
        let mut buf = [0_u8; 10];
        for (k, mv) in pairs {
            let mut delta = k - prev;
            prev = k;
            let mut n = 0_usize;
            while delta >= 0x80 {
                buf[n] = (delta as u8) | 0x80;
                delta >>= 7;
                n += 1;
            }
            buf[n] = delta as u8;
            n += 1;
            w.write_all(&buf[..n])?;
            w.write_all(&[mv])?;
        }
        w.flush()
    }

    pub fn load_from_reader<R: Read>(mut r: R) -> io::Result<Self> {
        let mut header = [0_u8; 24];
        r.read_exact(&mut header)?;
        if &header[0..8] != BOOK_MAGIC {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid WinningBook magic",
            ));
        }
        let version = u32::from_le_bytes(header[8..12].try_into().unwrap());
        let vct_max_depth = u16::from_le_bytes(header[12..14].try_into().unwrap());
        let count = u64::from_le_bytes(header[16..24].try_into().unwrap()) as usize;

        match version {
            BOOK_VERSION_V1 => {
                let mut entries =
                    FastHashMap::with_capacity_and_hasher(count, FastBuildHasher::default());
                let mut rec = [0_u8; 17];
                for _ in 0..count {
                    r.read_exact(&mut rec)?;
                    let k = u128::from_le_bytes(rec[0..16].try_into().unwrap());
                    let mv = rec[16];
                    if (mv as usize) >= BOARD_AREA {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("invalid move byte {mv} in WinningBook"),
                        ));
                    }
                    entries.insert(k, mv);
                }
                Ok(Self {
                    vct_max_depth,
                    entries,
                    compact_keys: Vec::new(),
                    compact_moves: Vec::new(),
                })
            }
            BOOK_VERSION_V2 => {
                let mut data = Vec::new();
                r.read_to_end(&mut data)?;
                let mut compact_keys = Vec::with_capacity(count);
                let mut compact_moves = Vec::with_capacity(count);
                let mut pos = 0_usize;
                let mut cur: u64 = 0;
                for _ in 0..count {
                    let mut delta: u64 = 0;
                    let mut shift = 0_u32;
                    loop {
                        let b = *data.get(pos).ok_or_else(|| {
                            io::Error::new(
                                io::ErrorKind::UnexpectedEof,
                                "truncated v2 WinningBook delta",
                            )
                        })?;
                        pos += 1;
                        delta |= ((b & 0x7F) as u64) << shift;
                        if (b & 0x80) == 0 {
                            break;
                        }
                        shift += 7;
                        if shift >= 64 {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "corrupt v2 WinningBook varint",
                            ));
                        }
                    }
                    let mv = *data.get(pos).ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "truncated v2 WinningBook move",
                        )
                    })?;
                    pos += 1;
                    if (mv as usize) >= BOARD_AREA {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("invalid move byte {mv} in v2 WinningBook"),
                        ));
                    }
                    cur = cur.wrapping_add(delta);
                    compact_keys.push(cur);
                    compact_moves.push(mv);
                }
                Ok(Self {
                    vct_max_depth,
                    entries: FastHashMap::default(),
                    compact_keys,
                    compact_moves,
                })
            }
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unsupported WinningBook version {version}"),
            )),
        }
    }

    pub fn load_from_bytes(bytes: &[u8]) -> io::Result<Self> {
        Self::load_from_reader(bytes)
    }

    pub fn load_from_file(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        Self::load_from_reader(BufReader::new(file))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_v2_roundtrip_matches_v1_exactly() {
        let mut b = WinningBook::new(5);
        b.insert_empty_board_center();
        b.insert_canonical(0x0123_4567_89ab_cdef_fedc_ba98_7654_3210, 42);
        b.insert_canonical(0xffff_0000_1111_2222_3333_4444_5555_6666, 200);

        let tmp = std::env::temp_dir().join("rg_v2_roundtrip_test.book");
        b.save_compact_v2(&tmp).expect("save v2");
        let loaded = WinningBook::load_from_file(&tmp).expect("load v2");
        let _ = std::fs::remove_file(&tmp);

        assert_eq!(loaded.len(), b.len());
        assert_eq!(loaded.vct_max_depth, 5);
        for (&k, &mv) in &b.entries {
            assert_eq!(loaded.lookup_oriented(k, 0), Some(mv as usize));
        }
    }

    #[test]
    fn merge_from_preserves_compact_v2_entries_and_saves() {
        let mut b1 = WinningBook::new(5);
        b1.insert_empty_board_center();
        let k_extra1 = 0x0123_4567_89ab_cdef_fedc_ba98_7654_3210;
        b1.insert_canonical(k_extra1, 42);

        let v2_path = std::env::temp_dir().join("rg_v2_merge_input.book");
        let out_path = std::env::temp_dir().join("rg_v2_merge_output.book");
        b1.save_compact_v2(&v2_path).expect("save v2");
        let reloaded_v2 = WinningBook::load_from_file(&v2_path).expect("load v2");
        let _ = std::fs::remove_file(&v2_path);

        // Single-input merge into an empty WinningBook (repro of `freestyle_solve --merge <v2>`).
        let mut merged = WinningBook::new(5);
        merged.merge_from(&reloaded_v2);
        assert_eq!(merged.len(), 2);
        assert!(merged.is_compact_v2());
        assert!(merged.is_usable_from_empty_board());

        // Merging another book with both overlapping and new keys keeps `merged`'s entry on overlap.
        let mut b2 = WinningBook::new(6);
        b2.insert_canonical(k_extra1, 99);
        let k_extra2 = 0xffff_0000_1111_2222_3333_4444_5555_6666;
        b2.insert_canonical(k_extra2, 200);
        merged.merge_from(&b2);

        assert_eq!(merged.len(), 3);
        assert_eq!(merged.vct_max_depth, 6);
        assert_eq!(merged.lookup_oriented(k_extra1, 0), Some(42));
        assert_eq!(merged.lookup_oriented(k_extra2, 0), Some(200));

        // Saving via `save_to_file` must preserve all v2 entries instead of writing a 0-entry v1 header.
        merged.save_to_file(&out_path).expect("save merged");
        let reloaded_merged = WinningBook::load_from_file(&out_path).expect("reload merged");
        let _ = std::fs::remove_file(&out_path);
        assert_eq!(reloaded_merged.len(), 3);
        assert!(reloaded_merged.is_usable_from_empty_board());
        assert_eq!(reloaded_merged.lookup_oriented(k_extra1, 0), Some(42));
        assert_eq!(reloaded_merged.lookup_oriented(k_extra2, 0), Some(200));
    }

    #[test]
    fn empty_and_openingless_books_are_not_usable_from_empty_board() {
        let empty_v1 = WinningBook::new(5);
        assert!(!empty_v1.is_usable_from_empty_board());

        let tmp = std::env::temp_dir().join("rg_empty_v2_test.book");
        empty_v1.save_compact_v2(&tmp).expect("save empty v2");
        let empty_v2 = WinningBook::load_from_file(&tmp).expect("load empty v2");
        let _ = std::fs::remove_file(&tmp);
        assert!(empty_v2.is_empty());
        assert!(!empty_v2.is_usable_from_empty_board());

        let mut openingless = WinningBook::new(5);
        openingless.insert_canonical(0x0123_4567_89ab_cdef_fedc_ba98_7654_3210, 42);
        assert!(!openingless.is_usable_from_empty_board());

        openingless.insert_empty_board_center();
        assert!(openingless.is_usable_from_empty_board());
    }
}
